//! Windows Service Control Manager (SCM) lifecycle integration for `nianlai-indexd`.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use nianlai_platform::{current_user_sid_string, validate_pipe_name, validate_sid_string};
use parking_lot::{Condvar, Mutex};
use tracing::{error, info, warn};
use windows_service::define_windows_service;
use windows_service::service::{
    Service, ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl,
    ServiceExitCode, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_dispatcher;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::service_core::{IndexdConfig, IndexdServer};

pub const SERVICE_NAME: &str = "NianlaiIndexd";
pub const SERVICE_DISPLAY_NAME: &str = "Nianlai Index Service";
pub const SERVICE_DESC: &str = "Read-only NTFS/USN file indexing service for Nianlai.";

const STATUS_WAIT_HINT: Duration = Duration::from_secs(10);
const UNINSTALL_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

static SERVICE_CONFIG: OnceLock<IndexdConfig> = OnceLock::new();

define_windows_service!(ffi_service_main, windows_service_main);

fn build_launch_arguments(
    pipe_name: &str,
    allowed_sid: Option<&str>,
    data_dir: Option<&Path>,
) -> Result<Vec<OsString>> {
    let valid_pipe = validate_pipe_name(pipe_name).map_err(|e| anyhow!("{e}"))?;
    let sid = match allowed_sid {
        Some(s) => validate_sid_string(s)
            .map_err(|e| anyhow!("{e}"))?
            .to_owned(),
        None => current_user_sid_string()
            .context("failed to determine current user SID for service pipe ACL")?,
    };

    let mut launch_arguments = vec![
        OsString::from("--service"),
        OsString::from("--pipe-name"),
        OsString::from(valid_pipe),
        OsString::from("--allowed-sid"),
        OsString::from(sid),
    ];
    if let Some(dir) = data_dir {
        launch_arguments.push(OsString::from("--data-dir"));
        launch_arguments.push(dir.as_os_str().to_os_string());
    }
    Ok(launch_arguments)
}

fn build_service_info(exe_path: &Path, launch_arguments: Vec<OsString>) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe_path.to_path_buf(),
        launch_arguments,
        dependencies: Vec::new(),
        account_name: None, // LocalSystem
        account_password: None,
    }
}

fn stop_service_and_wait(service: &Service, timeout: Duration) {
    if let Ok(status) = service.query_status()
        && status.current_state != ServiceState::Stopped
    {
        if status.current_state != ServiceState::StopPending
            && let Err(err) = service.stop()
        {
            let err = anyhow::Error::from(err);
            warn!(
                service = SERVICE_NAME,
                error = %format_args!("{err:#}"),
                "ignoring error while requesting service stop"
            );
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match service.query_status() {
                Ok(s) if s.current_state == ServiceState::Stopped => return,
                Ok(_) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => return,
            }
        }
        warn!(
            service = SERVICE_NAME,
            timeout_secs = timeout.as_secs(),
            "timed out waiting for Windows service to stop"
        );
    }
}

fn try_start_service(service: &Service) {
    match service.start::<&OsStr>(&[]) {
        Ok(()) => info!(service = SERVICE_NAME, "started Windows service"),
        Err(err) => {
            let err = anyhow::Error::from(err);
            warn!(
                service = SERVICE_NAME,
                error = %format_args!("{err:#}"),
                "failed to start Windows service automatically; registration remains intact"
            );
        }
    }
}

/// Installs `NianlaiIndexd` as an auto-start LocalSystem service scoped to `allowed_sid`
/// (defaulting to the installing user's SID so the pipe is never opened to `Everyone`),
/// then attempts to start it.
pub fn install_service(
    exe_path: &Path,
    pipe_name: &str,
    allowed_sid: Option<&str>,
    data_dir: Option<&Path>,
) -> Result<()> {
    let launch_arguments = build_launch_arguments(pipe_name, allowed_sid, data_dir)?;
    let service_info = build_service_info(exe_path, launch_arguments);

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("failed to open Windows Service Control Manager (run elevated)")?;

    let service = manager
        .create_service(
            &service_info,
            ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_STATUS | ServiceAccess::START,
        )
        .with_context(|| format!("failed to create Windows service {SERVICE_NAME}"))?;

    service
        .set_description(SERVICE_DESC)
        .with_context(|| format!("failed to set description for {SERVICE_NAME}"))?;

    try_start_service(&service);

    info!(service = SERVICE_NAME, exe = %exe_path.display(), "installed Windows service");
    Ok(())
}

/// Updates an existing `NianlaiIndexd` service in place (stopping it first, overwriting config
/// via `change_config` to avoid SCM `ERROR_SERVICE_MARKED_FOR_DELETE` races, and restarting it),
/// or installs it if it does not yet exist.
pub fn reinstall_service(
    exe_path: &Path,
    pipe_name: &str,
    allowed_sid: Option<&str>,
    data_dir: Option<&Path>,
) -> Result<()> {
    let launch_arguments = build_launch_arguments(pipe_name, allowed_sid, data_dir)?;
    let service_info = build_service_info(exe_path, launch_arguments);

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("failed to open Windows Service Control Manager (run elevated)")?;

    let service = match manager.open_service(
        SERVICE_NAME,
        ServiceAccess::CHANGE_CONFIG
            | ServiceAccess::QUERY_STATUS
            | ServiceAccess::STOP
            | ServiceAccess::START,
    ) {
        Ok(service) => service,
        Err(windows_service::Error::Winapi(err))
            if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) =>
        {
            drop(manager);
            return install_service(exe_path, pipe_name, allowed_sid, data_dir);
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to open Windows service {SERVICE_NAME}"));
        }
    };

    stop_service_and_wait(&service, UNINSTALL_STOP_TIMEOUT);

    service
        .change_config(&service_info)
        .with_context(|| format!("failed to update Windows service {SERVICE_NAME} config"))?;

    service
        .set_description(SERVICE_DESC)
        .with_context(|| format!("failed to set description for {SERVICE_NAME}"))?;

    try_start_service(&service);

    info!(service = SERVICE_NAME, exe = %exe_path.display(), "reinstalled Windows service");
    Ok(())
}

/// Stops (if running) and deletes the `NianlaiIndexd` Windows service.
pub fn uninstall_service() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("failed to open Windows Service Control Manager (run elevated)")?;

    let service = manager
        .open_service(
            SERVICE_NAME,
            ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS,
        )
        .with_context(|| format!("failed to open Windows service {SERVICE_NAME}"))?;

    stop_service_and_wait(&service, UNINSTALL_STOP_TIMEOUT);

    service
        .delete()
        .with_context(|| format!("failed to delete Windows service {SERVICE_NAME}"))?;

    info!(service = SERVICE_NAME, "uninstalled Windows service");
    Ok(())
}

/// Connects to the Windows Service Control Manager dispatcher and runs until stopped.
pub fn run_service(config: IndexdConfig) -> Result<()> {
    SERVICE_CONFIG
        .set(config)
        .map_err(|_| anyhow!("run_service can only be invoked once per process"))?;

    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
        .with_context(|| format!("failed to start Windows service dispatcher for {SERVICE_NAME}"))
}

fn windows_service_main(_arguments: Vec<OsString>) {
    let Some(config) = SERVICE_CONFIG.get().cloned() else {
        error!("windows_service_main invoked without IndexdConfig");
        return;
    };
    if let Err(err) = run_service_inner(config) {
        error!(error = %err, "Windows service terminated with error");
    }
}

fn run_service_inner(config: IndexdConfig) -> Result<()> {
    let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let handler_signal = Arc::clone(&stop_signal);

    let event_handler = move |control_event| -> ServiceControlHandlerResult {
        match control_event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let (lock, cvar) = &*handler_signal;
                *lock.lock() = true;
                cvar.notify_all();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)
        .with_context(|| format!("failed to register control handler for {SERVICE_NAME}"))?;

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StartPending,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::NO_ERROR,
        checkpoint: 1,
        wait_hint: STATUS_WAIT_HINT,
        process_id: None,
    });

    let server = match IndexdServer::bind(config) {
        Ok(s) => s,
        Err(err) => {
            let _ = status_handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Stopped,
                controls_accepted: ServiceControlAccept::empty(),
                exit_code: ServiceExitCode::Win32(1),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            });
            return Err(err);
        }
    };

    let mut handle = match server.start_background() {
        Ok(h) => h,
        Err(err) => {
            let _ = status_handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Stopped,
                controls_accepted: ServiceControlAccept::empty(),
                exit_code: ServiceExitCode::Win32(1),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            });
            return Err(err);
        }
    };

    if let Err(err) = status_handle
        .set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            exit_code: ServiceExitCode::NO_ERROR,
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
        .context("failed to report ServiceState::Running")
    {
        handle.stop();
        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(1),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        });
        return Err(err);
    }

    // Wait until SCM delivers Stop or Shutdown.
    {
        let (lock, cvar) = &*stop_signal;
        let mut stopped = lock.lock();
        while !*stopped {
            cvar.wait(&mut stopped);
        }
    }

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StopPending,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::NO_ERROR,
        checkpoint: 1,
        wait_hint: STATUS_WAIT_HINT,
        process_id: None,
    });

    handle.stop();

    status_handle
        .set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::NO_ERROR,
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
        .context("failed to report ServiceState::Stopped")?;

    Ok(())
}
