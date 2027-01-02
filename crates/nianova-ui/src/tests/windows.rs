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

#[cfg(windows)]
#[test]
#[ignore = "opens non-activating GPUI controls and native outlines on Windows"]
fn native_long_capture_host_geometry_and_cleanup() {
    use gpui_kit::{
        AppContext, Bounds, Context, ParentElement, Render, Window, WindowBounds, WindowKind,
        WindowOptions, div, open_window, point, px, size,
    };
    use nianova_ext_sdk::{ScreenMonitor, ScreenRect};
    use nianova_platform::{PhysRect, PlatformWindow, PlatformWindowShim};
    use nianova_ui_sdk::HostWindowActions;

    struct TestControl;
    impl Render for TestControl {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui_kit::IntoElement {
            div().child("Long capture test control")
        }
    }

    gpui_kit::application()
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .run(|cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |cx| {
                let actions = runtime::PlatformHostWindowActions;
                let work = PlatformWindow::primary_work_area();
                let (_, dpi) =
                    PlatformWindow::monitor_work_area_and_dpi_for_point(work.x + 32, work.y + 32);
                let id = PlatformWindow::monitor_id_for_point(work.x + 32, work.y + 32).unwrap();
                let display = cx.update(|cx| {
                    cx.displays()
                        .into_iter()
                        .find(|display| u64::from(display.id()) == id)
                        .unwrap()
                });
                let display_bounds = display.bounds();
                let scale = dpi as f32 / 96.;
                let screen = ScreenRect {
                    x: (f32::from(display_bounds.origin.x) * scale).round() as i32,
                    y: (f32::from(display_bounds.origin.y) * scale).round() as i32,
                    width: (f32::from(display_bounds.size.width) * scale).round() as u32,
                    height: (f32::from(display_bounds.size.height) * scale).round() as u32,
                };
                let monitor = ScreenMonitor {
                    id,
                    bounds: screen,
                    dpi,
                };
                let region = ScreenRect {
                    x: work.x + 32,
                    y: work.y + 32,
                    width: 48,
                    height: 40,
                };
                let expected = ScreenRect {
                    x: region.x + region.width as i32 + 24,
                    y: region.y,
                    width: (192. * scale).round() as u32,
                    height: (76. * scale).round() as u32,
                };
                let options = || WindowOptions {
                    kind: WindowKind::PopUp,
                    titlebar: None,
                    show: false,
                    focus: false,
                    display_id: Some(display.id()),
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(50.), px(50.)),
                        size(px(192.), px(76.)),
                    ))),
                    ..Default::default()
                };
                for cycle in 0..30 {
                    let (control, _) = cx
                        .update(|cx| open_window(options(), cx, |_, cx| cx.new(|_| TestControl)))
                        .await
                        .unwrap();
                    let hwnd = cx.update(|cx| {
                        control
                            .update(cx, |_, window, _| PlatformWindow::extract_hwnd(window))
                            .unwrap()
                            .unwrap()
                    });
                    let placed = ScreenMonitor {
                        bounds: expected,
                        ..monitor
                    };
                    cx.update(|cx| {
                        actions.show_long_capture_surface(control, placed, Some(region), cx)
                    })
                    .await
                    .unwrap();
                    assert!(PlatformWindow::is_window_visible(hwnd), "cycle {cycle}");
                    let client: PhysRect = PlatformWindow::get_client_rect_phys(hwnd).unwrap();
                    assert_eq!(
                        (client.x, client.y, client.w, client.h),
                        (
                            expected.x,
                            expected.y,
                            expected.width as i32,
                            expected.height as i32
                        ),
                        "cycle {cycle}"
                    );
                    let outer = PlatformWindow::get_window_rect_phys(hwnd).unwrap();
                    assert!(outer.x >= region.x + region.width as i32, "cycle {cycle}");
                    let border = actions
                        .show_capture_border(monitor, region)
                        .unwrap()
                        .unwrap();
                    drop(border);
                    if cycle == 0 {
                        let overlapping = cx
                            .update(|cx| actions.show_long_capture_surface(control, placed, Some(expected), cx))
                            .await;
                        let exclusion = PlatformWindow::window_capture_exclusion(hwnd);
                        assert_eq!(
                            overlapping.is_ok(),
                            exclusion == Ok(true),
                            "overlap must require verified capture exclusion on the actual control HWND"
                        );
                        assert_eq!(PlatformWindow::is_window_visible(hwnd), overlapping.is_ok());
                        eprintln!("native host monitor {screen:?}, DPI {dpi}, overlap exclusion {exclusion:?}");
                        cx.update(|cx| actions.show_long_capture_surface(control, placed, Some(region), cx))
                            .await
                            .unwrap();
                        let invalid = ScreenMonitor {
                            bounds: ScreenRect { width: 0, ..screen },
                            ..monitor
                        };
                        assert!(actions.show_capture_border(invalid, region).is_err());
                        assert!(PlatformWindow::is_window_visible(hwnd));
                        assert!(
                            actions
                                .show_capture_border(monitor, screen)
                                .unwrap()
                                .is_none()
                        );
                    }
                    cx.update(|cx| {
                        control
                            .update(cx, |_, window, _| window.remove_window())
                            .unwrap()
                    });
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                    while PlatformWindow::get_window_rect_phys(hwnd).is_some() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "control HWND leaked on cycle {cycle}"
                        );
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(10))
                            .await;
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}

#[cfg(windows)]
#[test]
#[ignore = "requires an interactive Windows desktop and real WGC region capture"]
fn native_long_capture_wgc_handoff_and_cleanup() {
    run_native_long_capture_wgc(false);
}

#[cfg(windows)]
#[test]
#[ignore = "covers the monitor with owned patterns and requires exclusive use of the desktop"]
fn native_long_capture_wgc_large_regions() {
    run_native_long_capture_wgc(true);
}

#[cfg(windows)]
fn run_native_long_capture_wgc(large_regions: bool) {
    use anyhow::{Context as _, Result, ensure};
    use gpui_kit::{
        AnyWindowHandle, AppContext, AsyncApp, Bounds, Context, DisplayId, ParentElement, Render,
        Styled, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div,
        open_window, point, px, rgb, size,
    };
    use nianova_ext_sdk::{
        CapturedRegionFrame, HostRegionCaptureSession, ScreenMonitor, ScreenRect,
    };
    use nianova_platform::{
        PhysRect, PlatformScreenCapture, PlatformWindow, PlatformWindowShim, ScreenCaptureBackend,
        desktop_monitor_layout,
    };
    use nianova_ui_sdk::HostWindowActions;
    use std::fmt::{Debug, Write as _};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    const CYCLES: usize = 30;
    const FIRST: [u32; 2] = [0xff0000, 0x00ff00];
    const UPDATED: [u32; 2] = [0x0000ff, 0xff0000];
    const MASK: [u32; 2] = [0xff00ff; 2];
    const CONTROL: [u32; 2] = [0x00ffff; 2];

    #[derive(Clone, Default)]
    struct CaptureTrace(Arc<Mutex<(usize, usize)>>);

    impl CaptureTrace {
        fn sessions(&self) -> (usize, usize) {
            *self.0.lock().unwrap()
        }
    }

    impl Subscriber for CaptureTrace {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.is_event() && metadata.target() == "nianova_platform::windows::capture"
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            unreachable!("capture timing is emitted as events")
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}

        fn event(&self, event: &Event<'_>) {
            struct Fields(String);
            impl Visit for Fields {
                fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
                    write!(self.0, " {}={value:?}", field.name()).unwrap();
                }
            }

            let fields = event.metadata().fields();
            let mut sessions = self.0.lock().unwrap();
            if fields.field("first_delivery_ms").is_some() {
                sessions.0 += 1;
            }
            if fields.field("timestamp_clamps").is_some() {
                sessions.1 += 1;
            }
            let mut values = Fields(String::new());
            event.record(&mut values);
            eprintln!("WGC stages{}", values.0);
        }
    }

    struct TestPattern([u32; 2]);
    impl Render for TestPattern {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui_kit::IntoElement {
            div()
                .size_full()
                .flex()
                .children(self.0.map(|color| div().flex_1().h_full().bg(rgb(color))))
        }
    }

    fn matches_pattern(frame: &CapturedRegionFrame, pattern: [u32; 2]) -> bool {
        let width = frame.bounds().width as usize;
        frame
            .rgba()
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .all(|(idx, pixel)| {
                let x = idx % width;
                // Ignore only the seam where a fractional-DPI pane edge can blend.
                if x.abs_diff(width / 2) <= 2 && pattern[0] != pattern[1] {
                    return true;
                }
                let color = pattern[usize::from(x >= width / 2)];
                let [_, r, g, b] = color.to_be_bytes();
                pixel[3] >= 240
                    && pixel[..3].iter().zip([r, g, b]).all(|(&actual, expected)| {
                        if expected == 0 {
                            actual <= 65
                        } else {
                            actual >= 150
                        }
                    })
            })
    }

    async fn open_pattern(
        display: DisplayId,
        rect: ScreenRect,
        pattern: [u32; 2],
        cx: &mut AsyncApp,
    ) -> Result<(AnyWindowHandle, gpui_kit::Entity<TestPattern>, isize)> {
        let options = WindowOptions {
            kind: WindowKind::PopUp,
            titlebar: None,
            show: false,
            focus: false,
            is_resizable: false,
            display_id: Some(display),
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(50.), px(50.)),
                size(px(rect.width as f32), px(rect.height as f32)),
            ))),
            window_background: WindowBackgroundAppearance::Opaque,
            ..Default::default()
        };
        let (handle, view) = cx
            .update(|cx| open_window(options, cx, move |_, cx| cx.new(|_| TestPattern(pattern))))
            .await?;
        let hwnd = cx
            .update(|cx| handle.update(cx, |_, window, _| PlatformWindow::extract_hwnd(window)))?
            .context("owned GPUI window lacks HWND")?;
        Ok((handle, view, hwnd))
    }

    async fn close_owned(windows: &[(AnyWindowHandle, isize)], cx: &mut AsyncApp) -> Result<()> {
        cx.update(|cx| {
            for &(handle, _) in windows {
                handle.update(cx, |_, window, _| window.remove_window())?;
            }
            Ok::<_, anyhow::Error>(())
        })?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while windows
            .iter()
            .any(|&(_, hwnd)| PlatformWindow::get_window_rect_phys(hwnd).is_some())
        {
            ensure!(Instant::now() < deadline, "owned HWND remained after close");
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        Ok(())
    }

    async fn start_stream(
        monitor: ScreenMonitor,
        region: ScreenRect,
        cx: &AsyncApp,
    ) -> Result<Box<dyn HostRegionCaptureSession>> {
        cx.background_executor()
            .spawn(async move { PlatformScreenCapture.start_region_session(monitor.id, region) })
            .await
            .context("start WGC region stream")
    }

    fn first_frame(session: &mut dyn HostRegionCaptureSession) -> Result<CapturedRegionFrame> {
        session
            .next_frame(Duration::from_secs(3))?
            .context("WGC first frame timed out")
    }

    async fn run_large_regions(cx: &mut AsyncApp, trace: CaptureTrace) -> Result<()> {
        const REPEATS: usize = 20;
        let (monitors, _) = desktop_monitor_layout()?;
        let actions = runtime::PlatformHostWindowActions;
        let (monitor, display) = monitors
            .into_iter()
            .filter_map(|monitor| {
                cx.update(|cx| actions.capture_display_id(monitor, cx))
                    .map(|display| (monitor, display))
            })
            .max_by_key(|(monitor, _)| {
                let bounds = monitor.bounds;
                (
                    bounds.width >= 1800 && bounds.height >= 1100,
                    u64::from(bounds.width) * u64::from(bounds.height),
                )
            })
            .context("no Windows monitor matched a GPUI display")?;
        let bounds = monitor.bounds;
        ensure!(
            bounds.width > 48 && bounds.height > 48,
            "fixture monitor is too small"
        );
        let mut missing = Vec::new();
        let mut clock_failures = Vec::new();
        for (name, width, height) in [
            ("400x300", 400, 300),
            ("1000x800", 1000, 800),
            ("1800x1100", 1800, 1100),
            ("near-full", bounds.width - 48, bounds.height - 48),
        ] {
            if width > bounds.width || height > bounds.height {
                missing.push(name);
                continue;
            }
            let region = ScreenRect {
                x: bounds.x + ((bounds.width - width) / 2) as i32,
                y: bounds.y + ((bounds.height - height) / 2) as i32,
                width,
                height,
            };
            let pad_x = ((bounds.width - width) / 2).min(16);
            let pad_y = ((bounds.height - height) / 2).min(16);
            let target_rect = ScreenRect {
                x: region.x - pad_x as i32,
                y: region.y - pad_y as i32,
                width: width + 2 * pad_x,
                height: height + 2 * pad_y,
            };
            let at = ScreenMonitor {
                bounds: target_rect,
                ..monitor
            };
            let (target, view, target_hwnd) = open_pattern(display, target_rect, FIRST, cx).await?;
            cx.update(|cx| actions.show_capture_surface(target, at, false, cx))
                .await?;
            ensure!(
                PlatformWindow::get_client_rect_phys(target_hwnd)
                    == Some(PhysRect {
                        x: target_rect.x,
                        y: target_rect.y,
                        w: target_rect.width as i32,
                        h: target_rect.height as i32,
                    }),
                "owned target did not fill {region:?}"
            );
            let mut starts = Vec::with_capacity(REPEATS);
            let mut updates = Vec::with_capacity(REPEATS);
            let mut closes = Vec::with_capacity(REPEATS);
            let mut slow_first = 0;
            for cycle in 1..=REPEATS {
                let (starts_before, stops_before) = trace.sessions();
                eprintln!(
                    "WGC start {name} cycle {cycle}/{REPEATS} {:?}",
                    std::time::SystemTime::now()
                );
                let (initial_pattern, updated_pattern) = if cycle % 2 == 1 {
                    (FIRST, UPDATED)
                } else {
                    (UPDATED, FIRST)
                };
                let (mask, _, mask_hwnd) = open_pattern(display, region, MASK, cx).await?;
                cx.update(|cx| {
                    actions.show_capture_surface(
                        mask,
                        ScreenMonitor {
                            bounds: region,
                            ..monitor
                        },
                        false,
                        cx,
                    )
                })
                .await?;
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                ensure!(
                    PlatformWindow::is_window_visible(mask_hwnd),
                    "{name} cycle {cycle}: mask hidden early"
                );
                PlatformWindow::hide_window(mask_hwnd);
                let hidden_at = Instant::now();
                ensure!(
                    !PlatformWindow::is_window_visible(mask_hwnd),
                    "{name} cycle {cycle}: mask did not hide"
                );
                ensure!(
                    PlatformWindow::is_window_visible(target_hwnd),
                    "{name} cycle {cycle}: target did not stay visible"
                );
                let mut stream = start_stream(monitor, region, cx)
                    .await
                    .with_context(|| format!("{name} cycle {cycle}: start"))?;
                let opened_at = Instant::now();
                let (stream, frame, first_poll_timeouts) = cx
                    .background_executor()
                    .spawn(async move {
                        let deadline = opened_at + Duration::from_secs(3);
                        let mut empty = 0;
                        loop {
                            if let Some(frame) = stream.next_frame(Duration::from_millis(50))? {
                                return Ok::<_, anyhow::Error>((stream, frame, empty));
                            }
                            empty += 1;
                            ensure!(Instant::now() < deadline, "WGC first frame timed out");
                        }
                    })
                    .await
                    .with_context(|| format!("{name} cycle {cycle}: first frame"))?;
                ensure!(
                    frame.bounds() == region,
                    "{name} cycle {cycle}: first frame bounds shifted"
                );
                let first_sample = frame.captured_at();
                let first_delivery = frame.delivered_at();
                ensure!(
                    first_sample >= hidden_at,
                    "{name} cycle {cycle}: first sample predates mask hide"
                );
                ensure!(
                    matches_pattern(&frame, initial_pattern),
                    "{name} cycle {cycle}: first pixels do not match owned target (mask: {}, other target: {})",
                    matches_pattern(&frame, MASK),
                    matches_pattern(&frame, updated_pattern)
                );
                drop(frame);
                let start_latency = first_delivery - hidden_at;
                if start_latency >= Duration::from_millis(350) {
                    slow_first += 1;
                }
                starts.push(start_latency);
                if first_sample > first_delivery {
                    let gap = first_sample - first_delivery;
                    clock_failures.push(format!(
                        "{name} cycle {cycle}: first sample {gap:?} after delivery"
                    ));
                }
                close_owned(&[(mask, mask_hwnd)], cx).await?;

                let changed_at = Instant::now();
                cx.update(|cx| {
                    view.update(cx, |view, cx| {
                        view.0 = updated_pattern;
                        cx.notify();
                    })
                });
                let (mut stream, update_latency, update_clock_error) = cx
                    .background_executor()
                    .spawn(async move {
                        let mut stream = stream;
                        let deadline = changed_at + Duration::from_secs(3);
                        let mut stale = 0;
                        let mut previous = 0;
                        let mut unrecognized = 0;
                        let (elapsed, clock_error) = loop {
                            if let Some(frame) = stream.next_frame(Duration::from_millis(50))? {
                                ensure!(frame.bounds() == region, "updated frame bounds shifted");
                                if frame.captured_at() < changed_at {
                                    stale += 1;
                                } else if matches_pattern(&frame, updated_pattern) {
                                    ensure!(
                                        frame.captured_at() > first_sample,
                                        "update reused the first sample"
                                    );
                                    break (
                                        frame.delivered_at() - changed_at,
                                        frame
                                            .captured_at()
                                            .checked_duration_since(frame.delivered_at())
                                            .filter(|gap| !gap.is_zero()),
                                    );
                                } else if matches_pattern(&frame, initial_pattern) {
                                    previous += 1;
                                } else {
                                    unrecognized += 1;
                                }
                            }
                            ensure!(
                                Instant::now() < deadline,
                                "updated owned pattern timed out (first delivery {start_latency:?}, stale {stale}, previous pattern {previous}, unrecognized {unrecognized})"
                            );
                        };
                        Ok::<_, anyhow::Error>((stream, elapsed, clock_error))
                    })
                    .await
                    .with_context(|| format!("{name} cycle {cycle}: update and release"))?;
                updates.push(update_latency);
                if let Some(gap) = update_clock_error {
                    clock_failures.push(format!(
                        "{name} cycle {cycle}: updated sample {gap:?} after delivery"
                    ));
                }
                if name == "400x300" && cycle == 1 {
                    stream.reset_stream(false)?;
                    cx.update(|cx| {
                        view.update(cx, |view, cx| {
                            view.0 = MASK;
                            cx.notify();
                        })
                    });
                    cx.background_executor()
                        .timer(Duration::from_millis(350))
                        .await;
                    ensure!(
                        stream.next_frame(Duration::ZERO)?.is_none(),
                        "paused WGC stream delivered a frame"
                    );
                    let resumed_at = Instant::now();
                    stream.reset_stream(true)?;
                    cx.update(|cx| {
                        view.update(cx, |view, cx| {
                            view.0 = updated_pattern;
                            cx.notify();
                        })
                    });
                    stream = cx
                        .background_executor()
                        .spawn(async move {
                            let deadline = resumed_at + Duration::from_secs(3);
                            loop {
                                if let Some(frame) = stream.next_frame(Duration::from_millis(50))? {
                                    ensure!(
                                        frame.captured_at() >= resumed_at,
                                        "WGC delivered a previous-generation sample"
                                    );
                                    if matches_pattern(&frame, updated_pattern) {
                                        return Ok::<_, anyhow::Error>(stream);
                                    }
                                }
                                ensure!(
                                    Instant::now() < deadline,
                                    "{name} cycle {cycle}: no current-generation pattern after delayed resume"
                                );
                            }
                        })
                        .await?;
                    eprintln!(
                        "WGC pause/resume: 350 ms without delivery, then a fresh owned pattern"
                    );
                }
                let close_latency = cx
                    .background_executor()
                    .spawn(async move {
                        let closing_at = Instant::now();
                        drop(stream);
                        closing_at.elapsed()
                    })
                    .await;
                closes.push(close_latency);
                ensure!(
                    trace.sessions() == (starts_before + 1, stops_before + 1),
                    "{name} cycle {cycle}: expected one first-delivery event and one worker stop"
                );
                eprintln!(
                    "{name} cycle {cycle}/{REPEATS}: first {start_latency:?} (setup {:?}, {first_poll_timeouts} empty polls), update {update_latency:?}, close {close_latency:?}",
                    opened_at - hidden_at
                );
            }

            for series in [&mut starts, &mut updates, &mut closes] {
                series.sort_unstable();
            }
            let p95 = (REPEATS * 95).div_ceil(100) - 1;
            eprintln!(
                "{name}, {width}x{height}, {} DPI, {REPEATS} cycles: hide-to-first P95 {:?}, max {:?}, {slow_first} starts >= 350 ms, change-to-delivery P95 {:?}, close P95 {:?}",
                monitor.dpi,
                starts[p95],
                starts[REPEATS - 1],
                updates[p95],
                closes[p95]
            );
            close_owned(&[(target, target_hwnd)], cx).await?;
        }
        ensure!(
            missing.is_empty() && clock_failures.is_empty(),
            "unsupported sizes on {bounds:?}: {missing:?}; {} sample/delivery inversions: {}",
            clock_failures.len(),
            clock_failures.join(", ")
        );
        Ok(())
    }

    async fn run(cx: &mut AsyncApp) -> Result<()> {
        let (monitors, cursor) = desktop_monitor_layout()?;
        let work = PlatformWindow::primary_work_area();
        let id = PlatformWindow::monitor_id_for_point(work.x + 32, work.y + 32)
            .context("primary capture monitor handle")?;
        let monitor = *monitors
            .iter()
            .find(|monitor| monitor.id == id)
            .context("primary capture monitor layout")?;
        let actions = runtime::PlatformHostWindowActions;
        let display = cx
            .update(|cx| actions.capture_display_id(monitor, cx))
            .context("primary GPUI display corresponding to WGC monitor")?;
        ensure!(
            work.w >= 560 && work.h >= 400,
            "insufficient work area for the fixture"
        );
        let x = work.x + 48;
        // Keep the fixture away from the pointer without moving it.
        let y = if cursor.y < work.y + work.h / 2 {
            work.y + work.h - 200
        } else {
            work.y + 48
        };
        let target_rect = ScreenRect {
            x,
            y,
            width: 224,
            height: 144,
        };
        let region = ScreenRect {
            x: x + 48,
            y: y + 36,
            width: 128,
            height: 72,
        };
        let mask_rect = ScreenRect {
            x: region.x - 4,
            y: region.y - 4,
            width: 136,
            height: 80,
        };
        let control_rect = ScreenRect {
            x: x + 256,
            y,
            width: 196,
            height: 64,
        };
        let at = |bounds| ScreenMonitor { bounds, ..monitor };
        let (target, target_view, target_hwnd) =
            open_pattern(display, target_rect, FIRST, cx).await?;
        cx.update(|cx| actions.show_capture_surface(target, at(target_rect), false, cx))
            .await?;
        let client =
            PlatformWindow::get_client_rect_phys(target_hwnd).context("target client bounds")?;
        ensure!(
            client
                == PhysRect {
                    x,
                    y,
                    w: 224,
                    h: 144
                },
            "owned target did not fill the expected region"
        );
        ensure!(
            PlatformWindow::is_window_visible(target_hwnd),
            "owned target is hidden"
        );
        let mut slowest_start = Duration::ZERO;
        let mut slowest_update = Duration::ZERO;
        for cycle in 1..=CYCLES {
            cx.update(|cx| {
                target_view.update(cx, |view, cx| {
                    view.0 = FIRST;
                    cx.notify();
                })
            });
            let (mask, _, mask_hwnd) = open_pattern(display, mask_rect, MASK, cx).await?;
            cx.update(|cx| actions.show_capture_surface(mask, at(mask_rect), false, cx))
                .await?;
            ensure!(
                PlatformWindow::is_window_visible(mask_hwnd),
                "cycle {cycle}: mask must start visible"
            );
            let (control, _, control_hwnd) =
                open_pattern(display, control_rect, CONTROL, cx).await?;
            cx.update(|cx| {
                actions.show_long_capture_surface(control, at(control_rect), Some(region), cx)
            })
            .await?;
            let outer = PlatformWindow::get_window_rect_phys(control_hwnd)
                .context("control outer bounds")?;
            ensure!(
                outer.x >= region.x + region.width as i32,
                "cycle {cycle}: control overlaps selected pixels"
            );
            if cycle == CYCLES && PlatformWindow::window_capture_exclusion(control_hwnd) == Ok(true)
            {
                // Put the cyan window over the rightmost 40 physical pixels of the region.
                let overlap = ScreenRect {
                    x: region.x + region.width as i32 - 40,
                    y: region.y,
                    ..control_rect
                };
                cx.update(|cx| {
                    actions.show_long_capture_surface(control, at(overlap), Some(region), cx)
                })
                .await?;
                let actual = PlatformWindow::get_window_rect_phys(control_hwnd)
                    .context("overlapping control outer bounds")?;
                ensure!(
                    actual.x <= overlap.x
                        && actual.x + actual.w >= region.x + region.width as i32
                        && actual.y <= overlap.y
                        && actual.y + actual.h >= overlap.y + 60,
                    "the control did not cover the intended part of the region"
                );
                ensure!(
                    PlatformWindow::window_capture_exclusion(control_hwnd) == Ok(true),
                    "overlapping control lost verified WDA exclusion"
                );
                eprintln!(
                    "WGC cycle {cycle}: visible cyan control overlaps the selection with verified WDA exclusion"
                );
            }

            let border = actions
                .show_capture_border(monitor, region)?
                .context("native outline not created")?;

            if cycle == 1 {
                let mut baseline = start_stream(monitor, region, cx).await?;
                let baseline_matches = cx
                    .background_executor()
                    .spawn(async move {
                        let frame = first_frame(&mut *baseline)?;
                        Ok::<_, anyhow::Error>(
                            frame.bounds() == region && matches_pattern(&frame, MASK),
                        )
                    })
                    .await?;
                ensure!(
                    baseline_matches,
                    "visible mask did not cover the region before handoff"
                );
                eprintln!("WGC baseline: visible mask covers the controlled rectangle");
            }

            let restore = cx
                .update(|cx| actions.hide_capture_overlays(vec![mask], control, cx))
                .await?;
            ensure!(
                !PlatformWindow::is_window_visible(mask_hwnd),
                "cycle {cycle}: mask did not hide"
            );
            ensure!(
                PlatformWindow::is_window_visible(control_hwnd),
                "cycle {cycle}: control unexpectedly hidden"
            );
            ensure!(
                PlatformWindow::is_window_visible(target_hwnd),
                "cycle {cycle}: target unexpectedly hidden"
            );
            let hidden_at = Instant::now();
            let mut stream = start_stream(monitor, region, cx)
                .await
                .with_context(|| format!("cycle {cycle} after hide"))?;
            let (stream, frame_time) = cx.background_executor().spawn(async move {
                let frame = first_frame(&mut *stream)?;
                ensure!(frame.bounds() == region, "first frame bounds shifted");
                ensure!(frame.captured_at() >= hidden_at, "first frame predates handoff");
                ensure!(
                    matches_pattern(&frame, FIRST),
                    "first frame did not match the owned target (mask pattern: {}, control pattern: {})",
                    matches_pattern(&frame, MASK), matches_pattern(&frame, CONTROL)
                );
                Ok::<_, anyhow::Error>((stream, frame.captured_at()))
            }).await.with_context(|| format!("cycle {cycle} first frame"))?;
            slowest_start = slowest_start.max(hidden_at.elapsed());

            // Commit only after inspecting the very first sample. Keep the other surfaces alive.
            drop(restore);
            close_owned(&[(mask, mask_hwnd)], cx).await?;
            let changed_at = Instant::now();
            cx.update(|cx| {
                target_view.update(cx, |view, cx| {
                    view.0 = UPDATED;
                    cx.notify();
                })
            });
            cx.background_executor()
                .spawn(async move {
                    let mut stream = stream;
                    let deadline = Instant::now() + Duration::from_secs(3);
                    loop {
                        if let Some(frame) = stream.next_frame(Duration::from_millis(50))? {
                            ensure!(frame.bounds() == region, "updated frame bounds shifted");
                            if frame.captured_at() >= changed_at && matches_pattern(&frame, UPDATED)
                            {
                                ensure!(
                                    frame.captured_at() > frame_time,
                                    "update reused first frame timestamp"
                                );
                                break;
                            }
                        }
                        ensure!(
                            Instant::now() < deadline,
                            "WGC did not deliver the updated target pattern"
                        );
                    }
                    drop(stream);
                    Ok::<_, anyhow::Error>(())
                })
                .await
                .with_context(|| format!("cycle {cycle} continuous update"))?;
            slowest_update = slowest_update.max(changed_at.elapsed());
            drop(border);
            close_owned(&[(control, control_hwnd)], cx).await?;
            eprintln!("WGC cycle {cycle}/{CYCLES}: first frame, update and cleanup");
        }
        close_owned(&[(target, target_hwnd)], cx).await?;
        eprintln!(
            "WGC {CYCLES} cycles at {} DPI, region {}x{} px; max hide-to-first-frame {slowest_start:?}, redraw-to-update-and-stop {slowest_update:?}",
            monitor.dpi, region.width, region.height
        );
        Ok(())
    }

    let trace = CaptureTrace::default();
    if large_regions {
        tracing::subscriber::set_global_default(trace.clone()).unwrap();
    }
    let (finished, outcome) = std::sync::mpsc::channel();
    gpui_kit::application()
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |cx| {
                let result = if large_regions {
                    run_large_regions(cx, trace).await
                } else {
                    run(cx).await
                };
                let _ = finished.send(result);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    outcome
        .try_recv()
        .expect("GPUI exited before running the WGC test")
        .unwrap();
}
