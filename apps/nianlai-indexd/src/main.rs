//! Entry point for the read-only `nianlai-indexd` Windows indexing service daemon.

mod service_core;
#[cfg(windows)]
mod win_service;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use nianlai_ext_sdk::StorageBucket;
use nianlai_ipc::DEFAULT_PIPE_NAME;
use nianlai_platform::{
    AppDirsBackend, PlatformAppDirs, validate_pipe_name, validate_sid_string,
};
use nianlai_store::{StorageScope, resolve_app_data_paths};
use parking_lot::Mutex;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

use crate::service_core::{IndexdConfig, IndexdServer, SERVICE_VERSION};

const USAGE: &str = "usage: nianlai-indexd [--console | --service | --install | --uninstall | --reinstall] [--pipe-name <name>] [--data-dir <path>] [--allowed-sid <sid>] [--version]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaemonMode {
    Console,
    Service,
    Install,
    Uninstall,
    Reinstall,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CliArgs {
    mode: DaemonMode,
    pipe_name: String,
    data_dir: Option<PathBuf>,
    allowed_sid: Option<String>,
    version: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            mode: DaemonMode::Console,
            pipe_name: DEFAULT_PIPE_NAME.to_owned(),
            data_dir: None,
            allowed_sid: None,
            version: false,
        }
    }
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
    let mut explicit_mode: Option<DaemonMode> = None;
    let mut iter = args.into_iter();

    let mut set_mode = |mode: DaemonMode| -> std::result::Result<(), String> {
        if let Some(prev) = explicit_mode
            && prev != mode
        {
            return Err(format!("conflicting mode flags\n{USAGE}"));
        }
        explicit_mode = Some(mode);
        parsed.mode = mode;
        Ok(())
    };

    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        match arg {
            "--console" => set_mode(DaemonMode::Console)?,
            "--service" => set_mode(DaemonMode::Service)?,
            "--install" => set_mode(DaemonMode::Install)?,
            "--uninstall" => set_mode(DaemonMode::Uninstall)?,
            "--reinstall" => set_mode(DaemonMode::Reinstall)?,
            "--version" => parsed.version = true,
            "--pipe-name" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --pipe-name <name>\n{USAGE}"))?;
                let value = value.as_ref();
                validate_pipe_name(value).map_err(|e| format!("{e}\n{USAGE}"))?;
                parsed.pipe_name = value.to_owned();
            }
            "--data-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --data-dir <path>\n{USAGE}"))?;
                let value = value.as_ref();
                if value.trim().is_empty() {
                    return Err(format!("value for --data-dir cannot be empty\n{USAGE}"));
                }
                parsed.data_dir = Some(PathBuf::from(value));
            }
            "--allowed-sid" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --allowed-sid <sid>\n{USAGE}"))?;
                let value = value.as_ref();
                validate_sid_string(value).map_err(|e| format!("{e}\n{USAGE}"))?;
                parsed.allowed_sid = Some(value.to_owned());
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--pipe-name=") {
                    validate_pipe_name(value).map_err(|e| format!("{e}\n{USAGE}"))?;
                    parsed.pipe_name = value.to_owned();
                } else if let Some(value) = arg.strip_prefix("--data-dir=") {
                    if value.trim().is_empty() {
                        return Err(format!("value for --data-dir cannot be empty\n{USAGE}"));
                    }
                    parsed.data_dir = Some(PathBuf::from(value));
                } else if let Some(value) = arg.strip_prefix("--allowed-sid=") {
                    validate_sid_string(value).map_err(|e| format!("{e}\n{USAGE}"))?;
                    parsed.allowed_sid = Some(value.to_owned());
                } else {
                    return Err(format!("unknown argument: {arg}\n{USAGE}"));
                }
            }
        }
    }

    Ok(parsed)
}

fn init_logging(log_dir: &Path, log_to_stdout: bool) -> Result<()> {
    let log_path = log_dir.join("nianlai-indexd.log");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;
    let file_writer = LogFileMakeWriter(Arc::new(Mutex::new(file)));
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let stdout_layer = log_to_stdout.then(|| fmt::layer().with_writer(std::io::stdout));
    tracing_subscriber::registry()
        .with(filter)
        .with(stdout_layer)
        .with(fmt::layer().with_ansi(false).with_writer(file_writer))
        .try_init()
        .map_err(|err| anyhow!("failed to initialize tracing subscriber: {err}"))?;

    tracing::info!(log_file = %log_path.display(), "nianlai-indexd logging initialized");
    Ok(())
}

fn run() -> Result<()> {
    let cli = parse_cli_args(std::env::args().skip(1)).map_err(|msg| anyhow!("{msg}"))?;
    if cli.version {
        println!("nianlai-indexd {SERVICE_VERSION}");
        return Ok(());
    }

    let exe_path = std::env::current_exe().context("failed to locate current executable path")?;
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| anyhow!("current executable has no parent directory"))?;

    let paths = resolve_app_data_paths(
        exe_dir,
        cli.data_dir.as_deref(),
        PlatformAppDirs.machine_data_base_dir().as_deref(),
        StorageScope::Machine,
    )
    .map_err(|e| anyhow!("failed to resolve machine storage paths: {e}"))?;
    paths
        .ensure_dirs()
        .map_err(|e| anyhow!("failed to prepare machine storage directories: {e}"))?;

    let log_to_stdout = cli.mode != DaemonMode::Service;
    init_logging(&paths.bucket_dir(StorageBucket::Logs), log_to_stdout)?;

    let config = IndexdConfig {
        pipe_name: cli.pipe_name.clone(),
        allowed_sid: cli.allowed_sid.clone(),
    };

    match cli.mode {
        DaemonMode::Console => {
            tracing::info!(
                pipe = %config.pipe_name,
                data_root = %paths.root.display(),
                "starting nianlai-indexd in console mode (press Ctrl-C to stop)"
            );
            let server = IndexdServer::bind(config)?;
            server.run();
            Ok(())
        }
        DaemonMode::Service => {
            #[cfg(windows)]
            {
                win_service::run_service(config)
            }
            #[cfg(not(windows))]
            {
                let _ = config;
                Err(anyhow!("--service mode is only supported on Windows"))
            }
        }
        DaemonMode::Install => {
            #[cfg(windows)]
            {
                win_service::install_service(
                    &exe_path,
                    &cli.pipe_name,
                    cli.allowed_sid.as_deref(),
                    cli.data_dir.as_deref(),
                )
            }
            #[cfg(not(windows))]
            {
                Err(anyhow!("--install is only supported on Windows"))
            }
        }
        DaemonMode::Uninstall => {
            #[cfg(windows)]
            {
                win_service::uninstall_service()
            }
            #[cfg(not(windows))]
            {
                Err(anyhow!("--uninstall is only supported on Windows"))
            }
        }
        DaemonMode::Reinstall => {
            #[cfg(windows)]
            {
                win_service::reinstall_service(
                    &exe_path,
                    &cli.pipe_name,
                    cli.allowed_sid.as_deref(),
                    cli.data_dir.as_deref(),
                )
            }
            #[cfg(not(windows))]
            {
                Err(anyhow!("--reinstall is only supported on Windows"))
            }
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_args_defaults_and_options() {
        let def = parse_cli_args::<_, &str>([]).unwrap();
        assert_eq!(def.mode, DaemonMode::Console);
        assert_eq!(def.pipe_name, DEFAULT_PIPE_NAME);
        assert!(def.data_dir.is_none());
        assert!(def.allowed_sid.is_none());
        assert!(!def.version);

        let full = parse_cli_args([
            "--service",
            "--pipe-name",
            "nianlai.custom.pipe",
            "--data-dir=C:\\ProgramData\\custom",
            "--allowed-sid",
            "S-1-5-21-100-200-300-1001",
            "--version",
        ])
        .unwrap();
        assert_eq!(full.mode, DaemonMode::Service);
        assert_eq!(full.pipe_name, "nianlai.custom.pipe");
        assert_eq!(
            full.data_dir,
            Some(PathBuf::from(r"C:\ProgramData\custom"))
        );
        assert_eq!(
            full.allowed_sid.as_deref(),
            Some("S-1-5-21-100-200-300-1001")
        );
        assert!(full.version);

        assert_eq!(
            parse_cli_args(["--install"]).unwrap().mode,
            DaemonMode::Install
        );
        assert_eq!(
            parse_cli_args(["--uninstall"]).unwrap().mode,
            DaemonMode::Uninstall
        );
        assert_eq!(
            parse_cli_args(["--console", "--pipe-name=my_pipe"])
                .unwrap()
                .pipe_name,
            "my_pipe"
        );
    }

    #[test]
    fn parse_cli_args_rejects_invalid_and_conflicting_flags() {
        assert!(parse_cli_args(["--install", "--uninstall"]).is_err());
        assert!(parse_cli_args(["--unknown"]).is_err());
        assert!(parse_cli_args(["--pipe-name"]).is_err());
        assert!(parse_cli_args(["--pipe-name", "bad\\pipe"]).is_err());
        assert!(parse_cli_args(["--data-dir", "   "]).is_err());
        assert!(parse_cli_args(["--allowed-sid", "WD"]).is_err());
    }

    #[test]
    fn parse_cli_args_reinstall_and_conflicts() {
        assert_eq!(
            parse_cli_args(["--reinstall"]).unwrap().mode,
            DaemonMode::Reinstall
        );
        assert!(parse_cli_args(["--reinstall", "--install"]).is_err());
        assert!(parse_cli_args(["--reinstall", "--uninstall"]).is_err());
        assert!(parse_cli_args(["--install", "--reinstall"]).is_err());
        assert!(parse_cli_args(["--uninstall", "--reinstall"]).is_err());
    }
}
