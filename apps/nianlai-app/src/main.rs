//! Nianlai desktop entry point (Phase 1 console subsystem for visible diagnostics).

mod registry;

use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use gpui_kit::QuitMode;
use nianlai_core::{
    AppSettings, CMD_APP_QUIT, CMD_FILE_COPY_PATH, CMD_FILE_DELETE, CMD_FILE_OPEN,
    CMD_FILE_RENAME, CMD_FILE_REVEAL, CMD_SEARCH_FULL, CMD_SEARCH_TOGGLE, CMD_SETTINGS_OPEN,
    CoreCommandCallback, CoreEvent, EventBus, ExtensionManager,
};
use nianlai_ext_sdk::{FileCategory, FileEntry, NianlaiError, StorageBucket};
use nianlai_index::{DEFAULT_PIPE_NAME, HybridIndexEngine};
use nianlai_platform::{
    AppDirsBackend, AutoLaunchBackend, FileOpsBackend, GlobalHotkeyBackend, HotkeyEvent,
    PlatformAppDirs, PlatformFileOps, TrayBackend, TrayEvent, TrayMouseButton,
    try_acquire_single_instance,
};
use nianlai_store::{AppStorage, SqliteAppStorage, StorageScope, resolve_app_data_paths};
use nianlai_ui::{
    AppServices, UiController, apply_theme_with_typography, load_exclusion_config,
    nianlai_icon_png, run_smoke_sequence, seed_preset_exclusions_if_needed,
};
use parking_lot::{Mutex, RwLock};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

const TRAY_TOOLTIP: &str = "拈来 Nianlai";
const AUTOLAUNCH_APP_NAME: &str = "Nianlai";

thread_local! {
    static NATIVE_HANDLES: RefCell<Option<TrayBackend>> = const { RefCell::new(None) };
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CliArgs {
    data_dir: Option<PathBuf>,
    smoke_test: bool,
    version: bool,
}

enum CoreCommandMsg {
    Execute {
        cmd_id: String,
        payload: Option<String>,
    },
}

enum AppSignal {
    IndexStatusChanged,
}

#[derive(Clone)]
struct LogFileMakeWriter(Arc<Mutex<fs::File>>);

struct LogFileWriter(Arc<Mutex<fs::File>>);

impl Write for LogFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().flush()
    }
}

impl<'a> fmt::MakeWriter<'a> for LogFileMakeWriter {
    type Writer = LogFileWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogFileWriter(Arc::clone(&self.0))
    }
}

fn parse_cli_args<I, S>(args: I) -> std::result::Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs::default();
    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        match arg {
            "--smoke-test" => parsed.smoke_test = true,
            "--version" => parsed.version = true,
            "--data-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --data-dir <path>".to_owned())?;
                let value = value.as_ref();
                if value.trim().is_empty() {
                    return Err("value for --data-dir cannot be empty".to_owned());
                }
                parsed.data_dir = Some(PathBuf::from(value));
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--data-dir=") {
                    if value.trim().is_empty() {
                        return Err("value for --data-dir cannot be empty".to_owned());
                    }
                    parsed.data_dir = Some(PathBuf::from(value));
                } else {
                    return Err(format!(
                        "unknown argument: {arg}\nusage: nianlai-app [--data-dir <path>] [--smoke-test] [--version]"
                    ));
                }
            }
        }
    }
    Ok(parsed)
}

fn init_logging(log_dir: &Path) -> Result<()> {
    let log_path = log_dir.join("nianlai.log");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;
    let file_writer = LogFileMakeWriter(Arc::new(Mutex::new(file)));
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stdout))
        .with(fmt::layer().with_ansi(false).with_writer(file_writer))
        .try_init()
        .map_err(|err| anyhow!("failed to initialize tracing subscriber: {err}"))?;

    tracing::info!(log_file = %log_path.display(), "logging initialized");
    Ok(())
}

fn build_file_entry_from_path(path_str: &str) -> FileEntry {
    let path = Path::new(path_str);
    let is_dir = path.is_dir();
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path_str.to_owned());
    let parent_dir = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = if is_dir {
        String::new()
    } else {
        path.extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let category = FileCategory::from_extension(&extension, is_dir);
    FileEntry {
        id: 0,
        name,
        path: path_str.to_owned(),
        parent_dir,
        extension,
        category,
        size_bytes: 0,
        modified_ts: 0,
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

fn dispatch_core_command(
    controller: &UiController,
    cmd_id: &str,
    payload: Option<&str>,
    cx: &mut gpui_kit::App,
) {
    match cmd_id {
        CMD_SEARCH_TOGGLE | CMD_SEARCH_FULL | CMD_SETTINGS_OPEN | CMD_APP_QUIT => {
            if let Err(err) = controller.execute_command(cmd_id, payload, cx) {
                tracing::warn!(cmd_id, error = %err, "core command failed");
            }
        }
        CMD_FILE_OPEN | CMD_FILE_REVEAL | CMD_FILE_COPY_PATH | CMD_FILE_DELETE => {
            let Some(path) = payload.filter(|p| !p.is_empty()) else {
                tracing::warn!(cmd_id, "core file command missing path payload");
                return;
            };
            let entry = build_file_entry_from_path(path);
            if let Err(err) = controller.execute_file_action(cmd_id, &entry, cx) {
                tracing::warn!(cmd_id, path, error = %err, "core file command failed");
            }
        }
        CMD_FILE_RENAME => {
            // Inline rename is driven directly by SearchView's in-window rename bar.
            tracing::debug!(
                cmd_id,
                payload,
                "CMD_FILE_RENAME is UI-only; ignored on core callback"
            );
        }
        other => {
            // Do not route back into ExtensionManager to avoid recursive callback loops.
            tracing::warn!(cmd_id = other, "unhandled core command callback");
        }
    }
}

fn run(cli: CliArgs) -> Result<()> {
    let exe_path = std::env::current_exe().context("failed to determine executable path")?;
    let exe_dir = exe_path
        .parent()
        .context("executable path has no parent directory")?;
    let app_dirs = PlatformAppDirs;

    let paths = resolve_app_data_paths(
        exe_dir,
        cli.data_dir.as_deref(),
        app_dirs.user_data_base_dir().as_deref(),
        StorageScope::User,
    )
    .map_err(|err| anyhow!("{err}"))?;
    let Some(_single_instance_guard) =
        try_acquire_single_instance(&paths.root).map_err(|err| anyhow!("{err}"))?
    else {
        eprintln!(
            "Nianlai is already running for data directory: {}",
            paths.root.display()
        );
        return Ok(());
    };
    paths.ensure_dirs().map_err(|err| anyhow!("{err}"))?;

    init_logging(&paths.bucket_dir(StorageBucket::Logs))?;
    tracing::info!(
        mode = ?paths.mode,
        root = %paths.root.display(),
        smoke_test = cli.smoke_test,
        "starting Nianlai"
    );

    let storage = Arc::new(SqliteAppStorage::open(paths).map_err(|err| anyhow!("{err}"))?);
    if let Err(err) = storage.clear_bucket(StorageBucket::Temp) {
        tracing::warn!(error = %err, "failed to clear stale temp bucket on startup");
    }

    let mut settings = AppSettings::load(storage.as_ref()).map_err(|err| anyhow!("{err}"))?;
    if settings.index_roots.is_empty() {
        let defaults = app_dirs.default_index_roots();
        if !defaults.is_empty() {
            settings.index_roots = defaults
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            if !cli.smoke_test
                && let Err(err) = settings.save(storage.as_ref())
            {
                tracing::warn!(error = %err, "failed to save seeded default index roots");
            }
        }
    }

    if let Err(err) = seed_preset_exclusions_if_needed(storage.as_ref()) {
        tracing::warn!(error = %err, "failed to seed preset exclusion rules");
    }
    let exclusion_config = load_exclusion_config(storage.as_ref(), &settings);
    // Portable mode does not auto-install/register `nianlai-indexd`, yet still attempts
    // to connect and falls back automatically per `docs/architecture.md` §5.9.1.
    let index_engine = Arc::new(
        HybridIndexEngine::new(exclusion_config, Some(DEFAULT_PIPE_NAME.to_owned()))
            .map_err(|err| anyhow!("{err}"))?,
    );
    index_engine.set_paused(settings.index_paused);

    let events = EventBus::new();
    let (hotkey_tx, hotkey_rx) = async_channel::unbounded::<HotkeyEvent>();
    let (tray_tx, tray_rx) = async_channel::unbounded::<TrayEvent>();
    let (cmd_tx, cmd_rx) = async_channel::unbounded::<CoreCommandMsg>();
    let (signal_tx, signal_rx) = async_channel::bounded::<AppSignal>(16);

    let tx_idx = signal_tx.clone();
    index_engine.set_status_callback(Arc::new(move || {
        let _ = tx_idx.try_send(AppSignal::IndexStatusChanged);
    }));

    let core_callback: CoreCommandCallback = Arc::new(move |cmd_id, payload| {
        cmd_tx
            .try_send(CoreCommandMsg::Execute {
                cmd_id: cmd_id.to_owned(),
                payload: payload.map(str::to_owned),
            })
            .map_err(|err| {
                NianlaiError::Other(format!("failed to enqueue core command {cmd_id}: {err}"))
            })
    });

    let mut manager = ExtensionManager::new(storage.clone(), events.clone());
    registry::register_builtin_extensions(&mut manager, core_callback)
        .map_err(|err| anyhow!("{err}"))?;
    manager.activate_all(&settings.disabled_extensions, &settings.hotkey_overrides);
    let ext_manager = Arc::new(RwLock::new(manager));

    let file_ops: Arc<dyn FileOpsBackend> = Arc::new(PlatformFileOps);
    let index_for_apps = Arc::clone(&index_engine);
    let ops_for_apps = Arc::clone(&file_ops);
    if let Err(err) = std::thread::Builder::new()
        .name("nianlai-app-discovery".into())
        .spawn(move || {
            let apps = ops_for_apps.discover_installed_apps();
            tracing::info!(count = apps.len(), "installed applications discovered");
            index_for_apps.set_apps(apps);
        })
    {
        tracing::warn!(error = %err, "failed to spawn app discovery thread");
    }

    if !cli.smoke_test {
        let roots: Vec<PathBuf> = settings.index_roots.iter().map(PathBuf::from).collect();
        if !roots.is_empty() {
            tracing::info!(roots = ?roots, "starting initial directory scan");
            index_engine.start_full_scan(roots);
        }
    } else {
        tracing::info!("smoke-test mode: skipping full directory scan");
    }

    let initial_theme = settings.theme;
    let initial_font_family = settings.font_family.clone();
    let initial_font_size_px = settings.effective_font_size_px();
    let smoke_mode = cli.smoke_test;

    GlobalHotkeyBackend::set_event_handler(hotkey_tx);
    TrayBackend::set_event_handler(tray_tx);

    let storage_ui = storage;
    let ext_ui = ext_manager;
    let index_ui = index_engine;
    let file_ops_ui = file_ops;
    let events_ui = events;

    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            if let Err(err) = apply_theme_with_typography(
                initial_theme,
                initial_font_family.as_deref(),
                initial_font_size_px,
                cx,
            ) {
                tracing::warn!(error = %err, ?initial_theme, "failed to apply initial theme");
            }

            let hotkeys = match GlobalHotkeyBackend::new() {
                Ok(backend) => Some(Rc::new(backend)),
                Err(err) => {
                    tracing::warn!(error = %err, "global hotkey backend unavailable");
                    None
                }
            };

            match TrayBackend::from_png_bytes(TRAY_TOOLTIP, nianlai_icon_png()) {
                Ok(tray) => {
                    NATIVE_HANDLES.with(|slot| {
                        *slot.borrow_mut() = Some(tray);
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "system tray icon unavailable");
                }
            }

            let autolaunch = match AutoLaunchBackend::new(AUTOLAUNCH_APP_NAME, &exe_path, &[]) {
                Ok(backend) => Some(Arc::new(backend)),
                Err(err) => {
                    tracing::warn!(error = %err, "auto-launch backend unavailable");
                    None
                }
            };

            let services = Rc::new(AppServices {
                storage: storage_ui,
                ext_manager: ext_ui,
                index_engine: index_ui,
                settings: RwLock::new(settings),
                file_ops: file_ops_ui,
                autolaunch,
                hotkeys,
                events: events_ui,
            });

            let controller = UiController::new(services, smoke_mode);
            let failures = controller.sync_os_hotkeys();
            if !failures.is_empty() {
                tracing::warn!(?failures, "some global hotkeys failed to register");
            }

            let ctrl_hk = controller.clone();
            cx.spawn(async move |cx| {
                while let Ok(event) = hotkey_rx.recv().await {
                    if event.pressed {
                        cx.update(|cx| ctrl_hk.handle_os_hotkey(event.id, cx));
                    }
                }
            })
            .detach();

            let ctrl_tray = controller.clone();
            cx.spawn(async move |cx| {
                while let Ok(TrayEvent::Click { rect, button }) = tray_rx.recv().await {
                    if matches!(button, TrayMouseButton::Left | TrayMouseButton::Right) {
                        cx.update(|cx| ctrl_tray.toggle_tray_popover(rect, cx));
                    }
                }
            })
            .detach();

            let ctrl_cmd = controller.clone();
            cx.spawn(async move |cx| {
                while let Ok(CoreCommandMsg::Execute { cmd_id, payload }) = cmd_rx.recv().await {
                    cx.update(|cx| dispatch_core_command(&ctrl_cmd, &cmd_id, payload.as_deref(), cx));
                }
            })
            .detach();

            let ctrl_sig = controller.clone();
            cx.spawn(async move |cx| {
                while let Ok(sig) = signal_rx.recv().await {
                    match sig {
                        AppSignal::IndexStatusChanged => {
                            cx.update(|cx| {
                                ctrl_sig
                                    .services()
                                    .events
                                    .publish(&CoreEvent::IndexStatusChanged);
                                ctrl_sig.notify_index_status_changed(cx);
                            });
                        }
                    }
                }
            })
            .detach();

            if smoke_mode {
                run_smoke_sequence(controller, cx);
            } else {
                tracing::info!("Nianlai ready (idle in system tray)");
            }
        });

    NATIVE_HANDLES.with(|slot| {
        *slot.borrow_mut() = None;
    });
    tracing::info!("Nianlai exited cleanly");
    Ok(())
}

fn main() -> ExitCode {
    let cli = match parse_cli_args(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("Error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    if cli.version {
        println!("nianlai {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    if let Err(err) = run(cli) {
        eprintln!("Error: {err:#}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use nianlai_core::EXT_CORE_ID;
    use nianlai_index::ExclusionRuleKind;
    use nianlai_store::{AppDataPaths, ExclusionRuleRecord, RunMode};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn parse_cli_args_handles_valid_flags_and_errors() {
        assert_eq!(parse_cli_args(Vec::<&str>::new()).unwrap(), CliArgs::default());
        assert_eq!(
            parse_cli_args(["--smoke-test", "--data-dir", r"D:\tmp\nl"]).unwrap(),
            CliArgs {
                data_dir: Some(PathBuf::from(r"D:\tmp\nl")),
                smoke_test: true,
                version: false,
            }
        );
        assert_eq!(
            parse_cli_args(["--data-dir=C:\\data", "--version"]).unwrap(),
            CliArgs {
                data_dir: Some(PathBuf::from(r"C:\data")),
                smoke_test: false,
                version: true,
            }
        );

        assert!(parse_cli_args(["--data-dir"]).is_err());
        assert!(parse_cli_args(["--data-dir", "   "]).is_err());
        assert!(parse_cli_args(["--data-dir="]).is_err());
        assert!(parse_cli_args(["--bogus"]).is_err());
    }

    #[test]
    fn registry_registers_core_extension_and_routes_callback() {
        let dir = TempDir::new().unwrap();
        let storage = Arc::new(
            SqliteAppStorage::open(AppDataPaths {
                mode: RunMode::Custom,
                scope: StorageScope::User,
                root: dir.path().to_path_buf(),
            })
            .unwrap(),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let cb: CoreCommandCallback = Arc::new(move |cmd, payload| {
            seen_clone
                .lock()
                .push((cmd.to_owned(), payload.map(str::to_owned)));
            Ok(())
        });

        let mut manager = ExtensionManager::new(storage, EventBus::new());
        registry::register_builtin_extensions(&mut manager, cb).unwrap();
        manager.activate_all(&BTreeSet::new(), &BTreeMap::new());

        assert!(manager.is_enabled(EXT_CORE_ID));
        manager.execute_command(CMD_SETTINGS_OPEN, None).unwrap();
        assert_eq!(
            *seen.lock(),
            vec![(CMD_SETTINGS_OPEN.to_owned(), None)]
        );
    }

    #[test]
    fn preset_exclusions_seed_once_and_respect_cleared_state() {
        use nianlai_index::preset_rule_packs;

        let dir = TempDir::new().unwrap();
        let storage = SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_path_buf(),
        })
        .unwrap();

        let settings = AppSettings {
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: Some(4096),
            ..AppSettings::default()
        };

        // Fresh DB seeds built-in presets exactly once.
        assert!(seed_preset_exclusions_if_needed(&storage).unwrap());
        let cfg = load_exclusion_config(&storage, &settings);
        assert!(!cfg.exclude_hidden);
        assert!(cfg.exclude_system);
        assert_eq!(cfg.max_file_size_bytes, Some(4096));
        assert_eq!(cfg.rules.len(), preset_rule_packs().len());

        // User intentionally clears all rules; subsequent startup must NOT re-seed.
        storage.db().replace_exclusion_rules(&[]).unwrap();
        assert!(!seed_preset_exclusions_if_needed(&storage).unwrap());
        assert!(load_exclusion_config(&storage, &settings).rules.is_empty());

        // Legacy unseeded DB with custom rules preserves them and marks seeded.
        let legacy_dir = TempDir::new().unwrap();
        let legacy = SqliteAppStorage::open(AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: legacy_dir.path().to_path_buf(),
        })
        .unwrap();
        legacy
            .db()
            .replace_exclusion_rules(&[ExclusionRuleRecord {
                id: "r1".into(),
                kind: "ext".into(),
                pattern: "tmp".into(),
                enabled: true,
                source_pack: Some("cache".into()),
                created_at: 1,
            }])
            .unwrap();
        assert!(!seed_preset_exclusions_if_needed(&legacy).unwrap());
        let legacy_cfg = load_exclusion_config(&legacy, &settings);
        assert_eq!(legacy_cfg.rules.len(), 1);
        assert_eq!(legacy_cfg.rules[0].kind, ExclusionRuleKind::Extension);
        assert_eq!(legacy_cfg.rules[0].pattern, "tmp");
    }

    #[test]
    fn build_file_entry_from_path_populates_metadata() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("notes.md");
        fs::write(&file, b"# hi").unwrap();

        let entry = build_file_entry_from_path(&file.to_string_lossy());
        assert_eq!(entry.name, "notes.md");
        assert_eq!(entry.extension, "md");
        assert_eq!(entry.category, FileCategory::Document);
        assert!(!entry.is_dir);

        let dir_entry = build_file_entry_from_path(&dir.path().to_string_lossy());
        assert!(dir_entry.is_dir);
        assert_eq!(dir_entry.category, FileCategory::Folder);
    }
}
