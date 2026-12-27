use crate::*;
use serde_json::Value;

#[test]
fn capture_visibility_prefers_non_flashing_exclusion_and_falls_back_cleanly() {
    use std::collections::BTreeSet;

    use runtime::{
        CaptureWindowSuppression, restore_suppressed_capture_windows,
        suppress_visible_windows_for_capture,
    };

    // Case 1: OS supports WDA_EXCLUDEFROMCAPTURE -> windows remain visible on screen, no hide/show flash.
    let visible = std::cell::RefCell::new(BTreeSet::from([1, 3]));
    let excluded = std::cell::RefCell::new(BTreeSet::new());
    let suppressed = suppress_visible_windows_for_capture(
        [1, 2, 3],
        |id| visible.borrow().contains(&id),
        |id| {
            excluded.borrow_mut().insert(id);
            true
        },
        |id| {
            excluded.borrow_mut().remove(&id);
        },
        |id| {
            visible.borrow_mut().remove(&id);
        },
        |id| {
            visible.borrow_mut().insert(id);
        },
    )
    .unwrap();
    assert_eq!(
        suppressed,
        [
            CaptureWindowSuppression::ExcludedFromCapture(1),
            CaptureWindowSuppression::ExcludedFromCapture(3),
        ]
    );
    assert_eq!(*visible.borrow(), BTreeSet::from([1, 3]));
    assert_eq!(*excluded.borrow(), BTreeSet::from([1, 3]));
    let still_open = BTreeSet::from([1, 2]);
    restore_suppressed_capture_windows(
        suppressed,
        |id| still_open.contains(id),
        |id| {
            excluded.borrow_mut().remove(&id);
        },
        |id| !visible.borrow().contains(id),
        |id| {
            visible.borrow_mut().insert(id);
        },
    );
    assert_eq!(*excluded.borrow(), BTreeSet::from([3]));
    assert_eq!(*visible.borrow(), BTreeSet::from([1, 3]));

    // Case 2: Fallback hide path restores only windows that were hidden and still open.
    let visible = std::cell::RefCell::new(BTreeSet::from([1, 3]));
    let suppressed = suppress_visible_windows_for_capture(
        [1, 2, 3],
        |id| visible.borrow().contains(&id),
        |_| false,
        |_| {},
        |id| {
            visible.borrow_mut().remove(&id);
        },
        |id| {
            visible.borrow_mut().insert(id);
        },
    )
    .unwrap();
    assert_eq!(
        suppressed,
        [
            CaptureWindowSuppression::Hidden(1),
            CaptureWindowSuppression::Hidden(3),
        ]
    );
    let still_open = BTreeSet::from([1, 2]);
    restore_suppressed_capture_windows(
        suppressed,
        |id| still_open.contains(id),
        |_| {},
        |id| !visible.borrow().contains(id),
        |id| {
            visible.borrow_mut().insert(id);
        },
    );
    assert_eq!(*visible.borrow(), BTreeSet::from([1]));

    // Case 3: Partial failure rolls back both excluded and hidden windows.
    let visible = std::cell::RefCell::new(BTreeSet::from([1, 3]));
    let excluded = std::cell::RefCell::new(BTreeSet::new());
    let result = suppress_visible_windows_for_capture(
        [1, 2, 3],
        |id| visible.borrow().contains(&id),
        |id| {
            if id == 1 {
                excluded.borrow_mut().insert(id);
                true
            } else {
                false
            }
        },
        |id| {
            excluded.borrow_mut().remove(&id);
        },
        |_| {},
        |id| {
            visible.borrow_mut().insert(id);
        },
    );
    assert!(result.is_err());
    assert!(excluded.borrow().is_empty());
    assert_eq!(*visible.borrow(), BTreeSet::from([1, 3]));
}

#[test]
fn file_action_routes_window_command_with_file_path() {
    use gpui_kit::App;
    use nianova_core::{AppSettings, EventBus, ExtensionManager};
    use nianova_ext_sdk::{
        CommandContribution, CommandHandler, EXT_API_VERSION, ExtensionHost, ExtensionKind,
        ExtensionManifest, FileEntry, NianovaExtension,
    };
    use nianova_index::HybridIndexEngine;
    use nianova_platform::{PlatformFileOps, PlatformThumbnails};
    use nianova_store::{AppDataPaths, RunMode, SqliteAppStorage, StorageScope};
    use nianova_ui_sdk::{UiContributionRegistry, WindowSlotFactory};
    use parking_lot::{Mutex, RwLock};
    use std::{collections::BTreeSet, rc::Rc, sync::Arc};

    const OWNER: &str = "test.window";
    const WINDOW: &str = "test.window.pin";
    const PLAIN: &str = "test.window.copy";
    const FOREIGN: &str = "test.window.foreign";
    const PATH: &str = r"C:\测试目录\海报.png";

    struct Handler(Arc<Mutex<Vec<String>>>);
    impl CommandHandler for Handler {
        fn execute(&self, payload: Option<&str>) -> nianova_ext_sdk::Result<()> {
            self.0.lock().push(payload.unwrap().to_owned());
            Ok(())
        }
    }

    struct Extension(ExtensionManifest, Arc<Mutex<Vec<String>>>);
    impl NianovaExtension for Extension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.0
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> nianova_ext_sdk::Result<()> {
            for command in [WINDOW, PLAIN, FOREIGN] {
                host.register_command(CommandContribution {
                    id: command.to_owned(),
                    title: command.to_owned(),
                    description: String::new(),
                    handler: Arc::new(Handler(self.1.clone())),
                })?;
            }
            Ok(())
        }

        fn deactivate(&self, _: &mut dyn ExtensionHost) {}
    }

    struct Factory(&'static str, &'static str, Arc<Mutex<Vec<String>>>);
    impl WindowSlotFactory for Factory {
        fn command_id(&self) -> &str {
            self.0
        }
        fn extension_id(&self) -> &str {
            self.1
        }
        fn open(&self, payload: Option<&str>, _: &mut App) -> nianova_ext_sdk::Result<()> {
            self.2.lock().push(payload.unwrap().to_owned());
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(
        SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_path_buf(),
        })
        .unwrap(),
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let launched = Arc::new(Mutex::new(Vec::new()));
    let events = EventBus::new();
    let mut manager = ExtensionManager::new(storage.clone(), events.clone());
    manager
        .register(Box::new(Extension(
            ExtensionManifest {
                id: OWNER.to_owned(),
                display_name: "window test".into(),
                version: "1.0.0".into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialExtension,
                description: String::new(),
                icon_key: None,
                permissions: Vec::new(),
                can_disable: true,
                default_enabled: true,
            },
            calls.clone(),
        )))
        .unwrap();
    manager.activate_all(&BTreeSet::new(), &Default::default());
    let mut contributions = UiContributionRegistry::default();
    contributions
        .register_window_factory(Arc::new(Factory(WINDOW, OWNER, launched.clone())))
        .unwrap();
    contributions
        .register_window_factory(Arc::new(Factory(
            FOREIGN,
            "test.unrelated",
            launched.clone(),
        )))
        .unwrap();
    let controller = UiController::new(
        Rc::new(AppServices {
            storage,
            events,
            ext_manager: Arc::new(RwLock::new(manager)),
            ui_contributions: Arc::new(RwLock::new(contributions)),
            index_engine: Arc::new(HybridIndexEngine::new(Default::default(), None).unwrap()),
            settings: RwLock::new(AppSettings::default()),
            file_ops: Arc::new(PlatformFileOps),
            search_locations: Default::default(),
            thumbnails: Arc::new(PlatformThumbnails),
            autolaunch: None,
            hotkeys: None,
            updater: None,
            mru_cache: Default::default(),
        }),
        true,
    );
    let entry = FileEntry {
        id: 0,
        name: "海报.png".into(),
        path: PATH.into(),
        parent_dir: String::new(),
        extension: "png".into(),
        category: nianova_ext_sdk::FileCategory::Image,
        size_bytes: 0,
        modified_ts: 0,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    };

    gpui_kit::platform::headless().run(move |cx| {
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                controller.execute_file_action(WINDOW, &entry, cx).unwrap();
                assert!(
                    launched.lock().is_empty(),
                    "window factory must be deferred"
                );
            });
            assert_eq!(&*launched.lock(), &[PATH]);
            assert!(calls.lock().is_empty());

            cx.update(|cx| {
                assert!(controller.execute_file_action(FOREIGN, &entry, cx).is_err());
                controller.execute_file_action(PLAIN, &entry, cx).unwrap();
                controller.execute_file_action(WINDOW, &entry, cx).unwrap();
                controller.set_extension_enabled(OWNER, false, cx).unwrap();
                assert!(controller.execute_file_action(WINDOW, &entry, cx).is_err());
                controller.set_extension_enabled(OWNER, true, cx).unwrap();
            });
            assert_eq!(
                &*launched.lock(),
                &[PATH],
                "queued work must not use a newer generation"
            );
            cx.update(|cx| controller.execute_file_action(PLAIN, &entry, cx).unwrap());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while calls.lock().is_empty() && std::time::Instant::now() < deadline {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(10))
                    .await;
            }
            assert_eq!(&*calls.lock(), &[PATH]);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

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
    use nianova_ext_sdk::{BlobRef, ExtBlobBucket, ExtensionStorage, NianovaError};
    use nianova_ui_sdk::{ExtensionUiContext, HostWindowActions, WindowSlotContext};
    use runtime::PlatformHostWindowActions;
    use std::sync::Arc;

    struct StubStorage;
    impl ExtensionStorage for StubStorage {
        fn get_setting_json(&self, _key: &str) -> nianova_ext_sdk::Result<Option<Value>> {
            Ok(None)
        }
        fn set_setting_json(&self, _key: &str, _value: Value) -> nianova_ext_sdk::Result<()> {
            Ok(())
        }
        fn remove_setting(&self, _key: &str) -> nianova_ext_sdk::Result<()> {
            Ok(())
        }
        fn put_blob(
            &self,
            _bucket: ExtBlobBucket,
            _key: &str,
            _bytes: &[u8],
        ) -> nianova_ext_sdk::Result<BlobRef> {
            Err(NianovaError::InvalidInput("unused".into()))
        }
        fn get_blob(&self, _blob: &BlobRef) -> nianova_ext_sdk::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn delete_blob(&self, _blob: &BlobRef) -> nianova_ext_sdk::Result<()> {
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

    // 2-column grid: 2 built-in entries + official entries (1 row = 336, 2 rows = 392, 3 rows = 448).
    assert_eq!(compute_tray_popover_height(0), POPOVER_HEIGHT_DP);
    assert_eq!(compute_tray_popover_height(1), 392.0);
    assert_eq!(compute_tray_popover_height(2), 392.0);
    assert_eq!(compute_tray_popover_height(3), 448.0);
    assert_eq!(compute_tray_popover_height(4), 448.0);
    assert_eq!(compute_tray_popover_height(10), 448.0);
}

#[test]
fn format_hotkey_error_zh_strips_english_platform_codes() {
    use nianova_ext_sdk::NianovaError;
    use runtime::format_hotkey_error_zh;

    for err in [
        NianovaError::Platform(
            "failed to register hotkey Alt+A: HotKey already registered (os error 1409)".into(),
        ),
        NianovaError::InvalidInput("unsupported hotkey key \"Comma\": parse error".into()),
        NianovaError::Conflict("hotkey Alt+A conflicts with 截图".into()),
        NianovaError::NotFound("hotkey binding not found".into()),
    ] {
        let msg = format_hotkey_error_zh(&err);
        assert!(!msg.is_empty());
        assert!(
            !msg.contains("failed")
                && !msg.contains("HotKey")
                && !msg.contains("os error")
                && !msg.contains("unsupported")
                && !msg.contains("platform"),
            "unexpected English error text in user message: {msg}"
        );
    }
}

#[test]
fn update_badge_reflects_pending_and_ready_states() {
    use std::sync::{Arc, Mutex};
    struct MockUpdater {
        state: Mutex<crate::UpdateUiState>,
    }
    impl crate::UpdateService for MockUpdater {
        fn snapshot(&self) -> crate::UpdateViewSnapshot {
            crate::UpdateViewSnapshot {
                current_version: "0.2.0".into(),
                is_custom_mode: false,
                is_portable_mode: false,
                state: self.state.lock().unwrap().clone(),
                last_checked_ts: None,
            }
        }
        fn check_now(&self) {}
        fn start_download(&self) {}
        fn cancel_download(&self) {}
        fn skip_version(&self, _version: &str) {}
        fn set_auto_download(&self, _enabled: bool) {}
        fn prepare_and_request_apply(&self) -> anyhow::Result<bool> {
            Ok(false)
        }
        fn open_gui_installer(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn open_release_page(&self, _url: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let idle: Arc<dyn crate::UpdateService> = Arc::new(MockUpdater {
        state: Mutex::new(crate::UpdateUiState::Idle),
    });
    assert!(!crate::has_pending_update_badge(None));
    assert!(!crate::has_pending_update_badge(Some(&idle)));

    for pending_state in [
        crate::UpdateUiState::Available {
            version: "0.3.0".into(),
            pub_date: "2026-12-24T00:00:00Z".into(),
            size_bytes: 1024,
            notes_md: "- fix".into(),
            release_url: "https://github.com/ppixiu/nianova/releases/tag/v0.3.0".into(),
        },
        crate::UpdateUiState::IncompatibleAvailable {
            version: "1.0.0".into(),
            pub_date: "2026-12-24T00:00:00Z".into(),
            size_bytes: 1024,
            reason: "major".into(),
            notes_md: String::new(),
            release_url: "https://github.com/ppixiu/nianova/releases/tag/v1.0.0".into(),
        },
        crate::UpdateUiState::ReadyToInstall {
            version: "0.3.0".into(),
            pub_date: "2026-12-24T00:00:00Z".into(),
            notes_md: String::new(),
            release_url: "https://github.com/ppixiu/nianova/releases/tag/v0.3.0".into(),
            incompatible: false,
        },
    ] {
        let svc: Arc<dyn crate::UpdateService> = Arc::new(MockUpdater {
            state: Mutex::new(pending_state),
        });
        assert!(crate::has_pending_update_badge(Some(&svc)));
    }
}
