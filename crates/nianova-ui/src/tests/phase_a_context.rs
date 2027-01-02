use crate::runtime::{
    AppServices, SHELL_APP_ACTION_COPY_AUMID, SHELL_APP_ACTION_COPY_PATH, SHELL_APP_ACTION_OPEN,
    SHELL_APP_ACTION_REVEAL, SHELL_APP_ACTION_RUN_AS_ADMIN, UiController,
};
use crate::search_window::shell_app_aumid_from_item;
use nianova_core::{AppSettings, CMD_FILE_RUN_AS_ADMIN, EventBus, ExtensionManager};
use nianova_ext_sdk::{
    CommandContribution, CommandHandler, EXT_API_VERSION, ExtensionHost, ExtensionKind,
    ExtensionManifest, FileCategory, FileEntry, NianovaError, NianovaExtension, SearchResultAction,
    SearchResultItem,
};
use nianova_index::HybridIndexEngine;
use nianova_platform::{
    AppDiscoveryBatch, AppDiscoveryPath, AppDiscoverySource, AppLaunchTarget, BuiltinAppScope,
    DiscoveredApp, DiscoveredAppTarget, FileOpsBackend, ShellLaunchSpec,
};
use nianova_store::{AppDataPaths, RunMode, SqliteAppStorage, StorageScope};
use nianova_ui_sdk::UiContributionRegistry;
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct MockFileOpsState {
    opened_paths: Vec<PathBuf>,
    admin_paths: Vec<PathBuf>,
    revealed_paths: Vec<PathBuf>,
    launched_aumids: Vec<String>,
    shell_targets: Vec<String>,
    admin_fail: Option<String>,
}

struct RecordingFileOps {
    state: Arc<Mutex<MockFileOpsState>>,
    batches: Vec<AppDiscoveryBatch>,
}

impl FileOpsBackend for RecordingFileOps {
    fn open_path(&self, path: &Path) -> nianova_ext_sdk::Result<()> {
        self.state.lock().opened_paths.push(path.to_path_buf());
        Ok(())
    }

    fn open_path_as_admin(&self, path: &Path) -> nianova_ext_sdk::Result<()> {
        let mut state = self.state.lock();
        state.admin_paths.push(path.to_path_buf());
        if let Some(err) = &state.admin_fail {
            return Err(NianovaError::Platform(err.clone()));
        }
        Ok(())
    }

    fn open_shell_target(&self, target: &ShellLaunchSpec) -> nianova_ext_sdk::Result<()> {
        self.state.lock().shell_targets.push(target.target.clone());
        Ok(())
    }

    fn reveal_in_explorer(&self, path: &Path) -> nianova_ext_sdk::Result<()> {
        self.state.lock().revealed_paths.push(path.to_path_buf());
        Ok(())
    }

    fn move_to_trash(&self, _path: &Path) -> nianova_ext_sdk::Result<()> {
        Ok(())
    }

    fn rename_path(&self, path: &Path, _new_name: &str) -> nianova_ext_sdk::Result<PathBuf> {
        Ok(path.to_path_buf())
    }

    fn discover_installed_apps(&self) -> Vec<FileEntry> {
        Vec::new()
    }

    fn launch_shell_app(&self, aumid: &str) -> nianova_ext_sdk::Result<()> {
        self.state.lock().launched_aumids.push(aumid.to_owned());
        Ok(())
    }

    fn discover_app_batches(
        &self,
        _options: &nianova_platform::AppDiscoveryOptions,
        _permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
    ) -> Vec<AppDiscoveryBatch> {
        self.batches.clone()
    }
}

type CommandCalls = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct RecordingHandler(CommandCalls, String);

impl CommandHandler for RecordingHandler {
    fn execute(&self, payload: Option<&str>) -> nianova_ext_sdk::Result<()> {
        self.0
            .lock()
            .push((self.1.clone(), payload.map(str::to_owned)));
        Ok(())
    }
}

struct RecExt {
    manifest: ExtensionManifest,
    command_ids: Vec<String>,
    calls: CommandCalls,
}

impl NianovaExtension for RecExt {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> nianova_ext_sdk::Result<()> {
        for id in &self.command_ids {
            host.register_command(CommandContribution {
                id: id.clone(),
                title: id.clone(),
                description: String::new(),
                handler: Arc::new(RecordingHandler(self.calls.clone(), id.clone())),
            })?;
        }
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

struct TestHarness {
    _temp: tempfile::TempDir,
    controller: UiController,
    mock_state: Arc<Mutex<MockFileOpsState>>,
    command_calls: CommandCalls,
}

fn make_harness(batches: Vec<AppDiscoveryBatch>, command_ids: &[&str]) -> TestHarness {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(
        SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_path_buf(),
        })
        .unwrap(),
    );
    let mock_state = Arc::new(Mutex::new(MockFileOpsState::default()));
    let mock = Arc::new(RecordingFileOps {
        state: mock_state.clone(),
        batches,
    });
    let command_calls = Arc::new(Mutex::new(Vec::new()));
    let mut mgr = ExtensionManager::new(storage.clone(), EventBus::new());
    mgr.register(Box::new(RecExt {
        manifest: ExtensionManifest {
            id: "test.phasea".into(),
            display_name: "phase a".into(),
            version: "1.0.0".into(),
            api_version: EXT_API_VERSION,
            kind: ExtensionKind::OfficialExtension,
            description: String::new(),
            icon_key: None,
            permissions: Vec::new(),
            can_disable: true,
            default_enabled: true,
        },
        command_ids: command_ids.iter().map(|s| (*s).to_owned()).collect(),
        calls: command_calls.clone(),
    }))
    .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let services = Rc::new(AppServices {
        storage,
        events: EventBus::new(),
        ext_manager: Arc::new(RwLock::new(mgr)),
        ui_contributions: Arc::new(RwLock::new(UiContributionRegistry::default())),
        index_engine: Arc::new(HybridIndexEngine::new(Default::default(), None).unwrap()),
        settings: RwLock::new(AppSettings::default()),
        file_ops: mock,
        search_locations: Default::default(),
        thumbnails: Arc::new(nianova_platform::PlatformThumbnails),
        autolaunch: None,
        hotkeys: None,
        updater: None,
        mru_cache: Default::default(),
    });
    let controller = UiController::new(services, false);
    TestHarness {
        _temp: dir,
        controller,
        mock_state,
        command_calls,
    }
}

fn capture_search_status_warnings(
    controller: &UiController,
    status: &str,
    cx: &mut gpui_kit::App,
) -> Vec<String> {
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    struct Warnings(Arc<Mutex<Vec<String>>>);

    impl Subscriber for Warnings {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.level() == &Level::WARN && metadata.target().ends_with("::runtime")
        }

        fn event(&self, event: &Event<'_>) {
            struct MessageValues(Vec<String>);
            impl Visit for MessageValues {
                fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        self.0.push(format!("{value:?}"));
                    }
                }
            }
            let mut fields = MessageValues(Vec::new());
            event.record(&mut fields);
            self.0.lock().extend(fields.0);
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    let warnings = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::with_default(Warnings(Arc::clone(&warnings)), || {
        controller.set_search_status(status.to_owned(), cx);
    });
    std::mem::take(&mut *warnings.lock())
}

#[test]
fn search_status_without_a_window_logs_a_warning_with_the_message() {
    let harness = make_harness(Vec::new(), &[]);
    let status = "search action failed during test";
    gpui_kit::platform::headless().run(move |cx| {
        let warnings = capture_search_status_warnings(&harness.controller, status, cx);
        cx.quit();
        assert!(
            warnings.iter().any(|message| message == status),
            "captured warning messages: {warnings:?}"
        );
    });
}

#[test]
#[ignore = "requires a Windows GPUI graphics session for a real search window"]
fn hidden_search_window_logs_warnings_while_visible_search_window_does_not() {
    let harness = make_harness(Vec::new(), &[]);
    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        harness.controller.open_or_toggle_search(false, None, cx);
        cx.spawn(async move |cx| {
            let controller = &harness.controller;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !controller.is_search_window_visible() && Instant::now() < deadline {
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
            }
            cx.update(|cx| {
                cx.quit();
                assert!(
                    controller.is_search_window_visible(),
                    "search window must open for the test"
                );
                let visible = capture_search_status_warnings(controller, "shown status", cx);
                assert!(visible.is_empty(), "visible window warnings: {visible:?}");

                let windows_before_hide = cx.windows();
                assert!(!windows_before_hide.is_empty());
                controller.hide_search("test", cx);
                assert!(!controller.is_search_window_visible());
                assert_eq!(cx.windows(), windows_before_hide);
                let status = "hidden search action failed during test";
                let hidden = capture_search_status_warnings(controller, status, cx);
                assert!(
                    hidden.iter().any(|message| message == status),
                    "hidden window warnings: {hidden:?}"
                );
            });
        })
        .detach();
    });
}

fn file_entry(path: &Path, is_dir: bool) -> FileEntry {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    FileEntry {
        id: 0,
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        parent_dir: path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        extension: ext.clone(),
        category: FileCategory::from_extension(&ext, is_dir),
        size_bytes: 0,
        modified_ts: 0,
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

fn make_launch_target(path: &Path, args: &str) -> Option<AppLaunchTarget> {
    Some(AppLaunchTarget {
        path: path.to_path_buf(),
        resolved_path: None,
        activity_ts: 0,
        arguments: Some(args.to_owned()),
        size_bytes: 1,
        is_hidden: false,
        is_system: false,
    })
}

fn shell_app(aumid: &str, display_name: &str, root: &Path, target: Option<&Path>) -> DiscoveredApp {
    DiscoveredApp {
        target: DiscoveredAppTarget::Shell {
            aumid: aumid.to_owned(),
            display_name: display_name.to_owned(),
        },
        scope: BuiltinAppScope::InstalledApps,
        root: root.to_path_buf(),
        launch_target: target.and_then(|p| make_launch_target(p, "")),
        activity_ts: 0,
    }
}

macro_rules! pump_until {
    ($cx:expr, $cond:expr) => {{
        let deadline = Instant::now() + Duration::from_secs(5);
        while !($cond) {
            assert!(Instant::now() < deadline, "condition timed out after 5s");
            $cx.background_executor()
                .timer(Duration::from_millis(20))
                .await;
        }
    }};
}

#[test]
fn file_run_as_admin_rejects_directory_and_routes_exe_to_backend() {
    let h = make_harness(Vec::new(), &[]);
    let controller = h.controller.clone();
    let state = h.mock_state.clone();
    let temp_root = h._temp.path().to_path_buf();
    gpui_kit::platform::headless().run(move |cx| {
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                let dir_entry = file_entry(&temp_root, true);
                let err = controller.execute_file_action(CMD_FILE_RUN_AS_ADMIN, &dir_entry, cx);
                assert!(err.is_err(), "directory must be rejected by run-as-admin");
            });
            // Allow any wrongly spawned background tasks a chance to run.
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            assert!(
                state.lock().admin_paths.is_empty(),
                "open_path_as_admin must never be called for a directory"
            );

            let exe = temp_root.join("demo.exe");
            std::fs::write(&exe, b"fake").unwrap();
            cx.update(|cx| {
                let entry = file_entry(&exe, false);
                controller
                    .execute_file_action(CMD_FILE_RUN_AS_ADMIN, &entry, cx)
                    .expect("exe run-as-admin should be accepted");
            });
            pump_until!(cx, state.lock().admin_paths.contains(&exe));
            assert_eq!(&state.lock().admin_paths, &vec![exe]);

            // Simulate backend elevation failure: must not panic and must invoke backend.
            let exe2 = temp_root.join("fail.exe");
            std::fs::write(&exe2, b"fake").unwrap();
            state.lock().admin_fail = Some("mock denied".into());
            cx.update(|cx| {
                controller
                    .execute_file_action(CMD_FILE_RUN_AS_ADMIN, &file_entry(&exe2, false), cx)
                    .unwrap();
            });
            pump_until!(cx, state.lock().admin_paths.contains(&exe2));
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

struct ShellAppsFixture {
    apps: Vec<DiscoveredApp>,
    install_dir: PathBuf,
    target_exe: PathBuf,
    upper_exe: PathBuf,
    msc_target: PathBuf,
    missing_install_dir: PathBuf,
}

fn shell_apps_fixture(base: &Path) -> ShellAppsFixture {
    let install_dir = base.join("InstallDir");
    let bin_dir = install_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let target_exe = bin_dir.join("tool.exe");
    let upper_exe = bin_dir.join("UPPER.EXE");
    let msc_target = install_dir.join("console.msc");
    std::fs::write(&target_exe, b"fake").unwrap();
    std::fs::write(&upper_exe, b"fake").unwrap();
    std::fs::write(&msc_target, b"fake").unwrap();
    let missing_install_dir = base.join("MissingInstallDir");

    let apps = vec![
        shell_app(
            "Test.Win32Tool!App",
            "Win32 Tool",
            &install_dir,
            Some(&target_exe),
        ),
        shell_app(
            "Test.Win32Upper!App",
            "Win32 Upper",
            &install_dir,
            Some(&upper_exe),
        ),
        shell_app("Test.UwpExisting!App", "UwpExisting", &install_dir, None),
        shell_app(
            "Test.UwpMissing!App",
            "UwpMissing",
            &missing_install_dir,
            None,
        ),
        DiscoveredApp {
            target: DiscoveredAppTarget::Shell {
                aumid: "Test.Win32Msc!App".into(),
                display_name: "Win32 Msc".into(),
            },
            scope: BuiltinAppScope::InstalledApps,
            root: install_dir.clone(),
            launch_target: make_launch_target(&msc_target, "/s"),
            activity_ts: 0,
        },
    ];
    ShellAppsFixture {
        apps,
        install_dir,
        target_exe,
        upper_exe,
        msc_target,
        missing_install_dir,
    }
}

fn batches_for(apps: Vec<DiscoveredApp>) -> Vec<AppDiscoveryBatch> {
    vec![AppDiscoveryBatch {
        source: AppDiscoverySource::AppsFolder,
        entries: apps,
        complete: true,
    }]
}

#[test]
fn shell_app_menu_info_reveal_admin_and_launch_actions() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = shell_apps_fixture(dir.path());
    let h = make_harness(batches_for(fixture.apps.clone()), &[]);
    let controller = h.controller.clone();
    let state = h.mock_state.clone();

    let key_tool = "shell-app:test.win32tool!app".to_owned();
    let key_upper = "shell-app:test.win32upper!app".to_owned();
    let key_uwp_exist = "shell-app:test.uwpexisting!app".to_owned();
    let key_uwp_miss = "shell-app:test.uwpmissing!app".to_owned();
    let key_msc = "shell-app:test.win32msc!app".to_owned();

    gpui_kit::platform::headless().run(move |cx| {
        cx.spawn(async move |cx| {
            cx.update(|cx| controller.refresh_launcher_apps(cx));
            pump_until!(cx, controller.shell_app_menu_info(&key_tool).is_some());

            // 1) shell_app_menu_info resolves aumid / target_path / install_dir by case-insensitive key.
            cx.update(|cx| {
                let info = controller.shell_app_menu_info(&key_tool).unwrap();
                assert_eq!(info.aumid, "Test.Win32Tool!App");
                assert_eq!(
                    info.target_path.as_deref(),
                    Some(fixture.target_exe.as_path())
                );
                assert_eq!(
                    info.install_dir.as_deref(),
                    Some(fixture.install_dir.as_path())
                );

                let uwp_info = controller.shell_app_menu_info(&key_uwp_exist).unwrap();
                assert_eq!(uwp_info.target_path, None);
                assert_eq!(
                    uwp_info.install_dir.as_deref(),
                    Some(fixture.install_dir.as_path())
                );

                let uwp_miss_info = controller.shell_app_menu_info(&key_uwp_miss).unwrap();
                assert_eq!(
                    uwp_miss_info.install_dir.as_deref(),
                    Some(fixture.missing_install_dir.as_path())
                );
                assert!(
                    controller
                        .shell_app_menu_info("shell-app:not.there")
                        .is_none()
                );

                // 2) OPEN routes through launch_shell_app with the exact AUMID.
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_OPEN, &key_tool, cx)
                    .unwrap();

                // 3) RUN_AS_ADMIN allowed for .exe and uppercase .EXE targets.
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_RUN_AS_ADMIN, &key_tool, cx)
                    .unwrap();
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_RUN_AS_ADMIN, &key_upper, cx)
                    .unwrap();

                // 4) RUN_AS_ADMIN rejected for non-.exe target, missing target, and unknown app.
                assert!(
                    controller
                        .execute_shell_app_action(SHELL_APP_ACTION_RUN_AS_ADMIN, &key_msc, cx)
                        .is_err()
                );
                assert!(
                    controller
                        .execute_shell_app_action(SHELL_APP_ACTION_RUN_AS_ADMIN, &key_uwp_exist, cx)
                        .is_err()
                );
                assert!(
                    controller
                        .execute_shell_app_action(
                            SHELL_APP_ACTION_RUN_AS_ADMIN,
                            "shell-app:unknown.app",
                            cx
                        )
                        .is_err()
                );

                // 5) REVEAL with target_path calls reveal_in_explorer.
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_REVEAL, &key_tool, cx)
                    .unwrap();
                // 6) REVEAL with only an existing install_dir calls open_path on the directory.
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_REVEAL, &key_uwp_exist, cx)
                    .unwrap();
                // 7) REVEAL with nonexistent install_dir fails without touching backend.
                assert!(
                    controller
                        .execute_shell_app_action(SHELL_APP_ACTION_REVEAL, &key_uwp_miss, cx)
                        .is_err()
                );

                assert!(
                    controller
                        .execute_shell_app_action("shell_app.bogus", &key_tool, cx)
                        .is_err()
                );
            });

            pump_until!(cx, {
                let s = state.lock();
                s.launched_aumids.contains(&"Test.Win32Tool!App".to_owned())
                    && s.admin_paths.contains(&fixture.target_exe)
                    && s.admin_paths.contains(&fixture.upper_exe)
                    && s.revealed_paths.contains(&fixture.target_exe)
                    && s.opened_paths.contains(&fixture.install_dir)
            });

            let s = state.lock();
            assert_eq!(s.launched_aumids, vec!["Test.Win32Tool!App".to_owned()]);
            assert!(!s.admin_paths.contains(&fixture.msc_target));
            assert_eq!(s.revealed_paths, vec![fixture.target_exe.clone()]);
            assert_eq!(s.opened_paths, vec![fixture.install_dir.clone()]);
            drop(s);

            // 8) Published LauncherApp metadata reaches index engine with non-empty subtitle.
            let engine = controller.services().index_engine.clone();
            let query_gen = engine.next_query_gen();
            let (hits, _) = engine
                .search(
                    "Win32 Tool",
                    FileCategory::App,
                    20,
                    &HashMap::new(),
                    query_gen,
                )
                .expect("index engine search should succeed");
            let item = hits
                .iter()
                .find(|i| i.id == key_tool)
                .expect("shell launcher row should be published to index engine");
            assert_eq!(
                item.subtitle,
                fixture
                    .target_exe
                    .parent()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            );
            assert!(!item.subtitle.is_empty());

            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

#[test]
fn shell_app_copy_path_and_copy_aumid_actions() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = shell_apps_fixture(dir.path());
    let h = make_harness(batches_for(fixture.apps.clone()), &[]);
    let controller = h.controller.clone();
    let key_tool = "shell-app:test.win32tool!app".to_owned();
    let key_uwp_exist = "shell-app:test.uwpexisting!app".to_owned();
    let missing_key = "shell-app:Contoso.Missing!App".to_owned();

    gpui_kit::platform::headless().run(move |cx| {
        cx.spawn(async move |cx| {
            cx.update(|cx| controller.refresh_launcher_apps(cx));
            pump_until!(cx, controller.shell_app_menu_info(&key_tool).is_some());

            cx.update(|cx| {
                // Known Shell app with target_path: copies the target path.
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_COPY_PATH, &key_tool, cx)
                    .unwrap();
                let copied = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .expect("clipboard should contain copied path");
                assert_eq!(copied, fixture.target_exe.to_string_lossy().as_ref());

                // Copy AUMID for a catalog app writes its exact AUMID.
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_COPY_AUMID, &key_uwp_exist, cx)
                    .unwrap();
                let copied = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .expect("clipboard should contain copied aumid");
                assert_eq!(copied, "Test.UwpExisting!App");

                // UWP app without target_path: copy path is rejected.
                assert!(
                    controller
                        .execute_shell_app_action(SHELL_APP_ACTION_COPY_PATH, &key_uwp_exist, cx)
                        .is_err()
                );

                // Copy AUMID fallback from "shell-app:<aumid>" key even if app is not in catalog.
                controller
                    .execute_shell_app_action(SHELL_APP_ACTION_COPY_AUMID, &missing_key, cx)
                    .unwrap();
                let copied = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .expect("clipboard should contain fallback aumid");
                assert_eq!(copied, "Contoso.Missing!App");

                // Bare "shell-app:" prefix with empty AUMID -> error.
                assert!(
                    controller
                        .execute_shell_app_action(SHELL_APP_ACTION_COPY_AUMID, "shell-app:", cx)
                        .is_err()
                );
            });
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

#[test]
fn command_result_context_execution_and_fallback_routing() {
    let h = make_harness(Vec::new(), &["plugin.calc.pin", "plugin.calc.remove"]);
    let controller = h.controller.clone();
    let calls = h.command_calls.clone();

    gpui_kit::platform::headless().run(move |cx| {
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                // Secondary action with its own command_id and payload.
                let action = SearchResultAction {
                    id: "act.pin".into(),
                    label: "固定".into(),
                    command_id: "plugin.calc.pin".into(),
                    payload: Some("--pin=top".into()),
                    is_danger: false,
                };
                controller
                    .execute_command(&action.command_id, action.payload.as_deref(), cx)
                    .unwrap();

                // Fallback when only command_id is present (no secondary_actions): uses item payload.
                controller
                    .execute_command("plugin.calc.remove", Some("item-payload"), cx)
                    .unwrap();

                // Unknown command must surface an error (SearchView turns it into status text).
                assert!(
                    controller
                        .execute_command("plugin.does.not.exist", None, cx)
                        .is_err()
                );
            });
            assert_eq!(
                &*calls.lock(),
                &[
                    ("plugin.calc.pin".to_owned(), Some("--pin=top".to_owned())),
                    (
                        "plugin.calc.remove".to_owned(),
                        Some("item-payload".to_owned())
                    ),
                ]
            );
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

#[test]
fn context_menu_target_classification_boundaries() {
    let make = |id: &str, has_file: bool, cmd: Option<&str>, secondary: bool| {
        let file_entry = has_file.then(|| file_entry(Path::new(r"C:\Tools\sample.exe"), false));
        SearchResultItem {
            id: id.into(),
            title: "t".into(),
            subtitle: String::new(),
            kind_label: String::new(),
            icon_key: None,
            file_entry,
            command_id: cmd.map(str::to_owned),
            payload: None,
            score: 0,
            is_top_row: false,
            source_name: "test".into(),
            placement: None,
            secondary_actions: if secondary {
                vec![SearchResultAction {
                    id: "a".into(),
                    label: "A".into(),
                    command_id: "plugin.a".into(),
                    payload: None,
                    is_danger: false,
                }]
            } else {
                Vec::new()
            },
        }
    };

    // Pure shell row: routed as shell app.
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:Contoso.App!App", false, None, false)),
        Some("Contoso.App!App")
    );
    // Shell id + secondary_actions + no command_id still classifies as shell app.
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:Contoso.App!App", false, None, true)),
        Some("Contoso.App!App")
    );
    // Shell id WITH command_id is treated as command/plugin row, not shell app.
    assert_eq!(
        shell_app_aumid_from_item(&make(
            "shell-app:Contoso.App!App",
            false,
            Some("plugin.a"),
            true
        )),
        None
    );
    // Whitespace-only AUMID is rejected as shell id.
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:   ", false, None, true)),
        None
    );
    // Rows with file_entry or neither shell id nor command metadata -> not shell.
    assert_eq!(
        shell_app_aumid_from_item(&make("shell-app:Contoso.App", true, None, false)),
        None
    );
    assert_eq!(
        shell_app_aumid_from_item(&make("plugin:row1", false, None, true)),
        None
    );
}
