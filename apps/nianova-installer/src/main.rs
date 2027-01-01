//! Self-contained GUI installer and uninstaller for Nianova.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod payload;
mod ui;
mod win;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail};

use crate::payload::{
    MANIFEST_FILENAME, UpgradeKind, classify_upgrade, hex_encode, pack_installer,
    read_and_verify_archive, read_trailer,
};
use crate::ui::{
    InstallOptions, ServiceDecision, UninstallOptions, WorkerEvent, run_install_gui,
    run_install_worker, run_uninstall_gui, run_uninstall_worker,
};
use crate::win::{
    InstallScope, ServiceOpOutcome, UNINSTALL_EXE_NAME, append_installer_log,
    attach_parent_console_if_cli, default_install_dir_for_scope, detect_existing_installs,
    detect_install_in_dir, is_protected_system_path, paths_equal_case_insensitive,
    query_indexd_service, recommended_scope, replace_staged_indexd_and_reinstall,
    schedule_self_delete, validate_install_dir,
};

const USAGE: &str = "\
usage:
  nianova-installer [--install-dir <path>] [--scope <user|system>]
  nianova-installer --uninstall [--install-dir <path>] [--scope <user|system>]
  nianova-installer --silent [--install-dir <path>] [--scope <user|system>] [--update] [--wait-pid <pid>] [--relaunch] [--no-shortcuts] [--no-registry] [--no-service] [--purge-data] [--autolaunch] [--install-service] [--allowed-sid <sid>] [--replace-existing-service | --skip-service-overwrite]
  nianova-installer --silent-uninstall [--install-dir <path>] [--scope <user|system>] [--no-registry] [--no-service] [--purge-data]
  nianova-installer --replace-service --install-dir <path> [--allowed-sid <sid>]
  nianova-installer --pack --input-dir <dir> --out <exe> --version <semver> [--min-compatible-version <semver>]
  nianova-installer --verify --package <exe>
  nianova-installer --smoke-test
  nianova-installer --version | --help";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CliArgs {
    pack: bool,
    verify: bool,
    input_dir: Option<PathBuf>,
    out_path: Option<PathBuf>,
    package_path: Option<PathBuf>,
    version_value: Option<String>,
    min_compatible_version: Option<String>,
    install_dir: Option<PathBuf>,
    scope: Option<InstallScope>,
    silent: bool,
    silent_uninstall: bool,
    uninstall: bool,
    replace_service: bool,
    allowed_sid: Option<String>,
    replace_existing_service: bool,
    skip_service_overwrite: bool,
    no_shortcuts: bool,
    no_registry: bool,
    no_service: bool,
    autolaunch: bool,
    install_service: bool,
    update_mode: bool,
    wait_pid: Option<u32>,
    relaunch: bool,
    purge_data: bool,
    smoke_test: bool,
    print_version: bool,
    help: bool,
}

impl CliArgs {
    fn is_cli_mode(&self) -> bool {
        self.pack
            || self.verify
            || self.silent
            || self.silent_uninstall
            || self.replace_service
            || self.smoke_test
            || self.print_version
            || self.help
    }

    fn has_explicit_mode(&self) -> bool {
        self.is_cli_mode() || self.uninstall
    }
}

/// Returns `true` when launching without an explicit CLI/GUI mode should automatically enter
/// uninstall mode (either because the binary is named `uninstall.exe` or because it is a lean
/// stub placed beside `installed-manifest.json`).
pub fn should_auto_uninstall(
    cli_has_explicit_mode: bool,
    exe_path: &Path,
    has_trailer: bool,
    has_sibling_manifest: bool,
) -> bool {
    if cli_has_explicit_mode {
        return false;
    }
    let is_uninstall_exe = exe_path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(UNINSTALL_EXE_NAME));
    is_uninstall_exe || (!has_trailer && has_sibling_manifest)
}

fn parse_args<I, S>(args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs::default();
    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        match arg {
            "--pack" => parsed.pack = true,
            "--verify" => parsed.verify = true,
            "--silent" => parsed.silent = true,
            "--silent-uninstall" => parsed.silent_uninstall = true,
            "--uninstall" => parsed.uninstall = true,
            "--replace-service" => parsed.replace_service = true,
            "--replace-existing-service" => parsed.replace_existing_service = true,
            "--skip-service-overwrite" => parsed.skip_service_overwrite = true,
            "--no-shortcuts" => parsed.no_shortcuts = true,
            "--no-registry" => parsed.no_registry = true,
            "--no-service" => parsed.no_service = true,
            "--autolaunch" => parsed.autolaunch = true,
            "--install-service" => parsed.install_service = true,
            "--update" => parsed.update_mode = true,
            "--relaunch" => parsed.relaunch = true,
            "--wait-pid" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --wait-pid\n{USAGE}"))?;
                let pid = v.as_ref().parse::<u32>().map_err(|_| {
                    anyhow::anyhow!(
                        "invalid --wait-pid {:?}: expected positive integer\n{USAGE}",
                        v.as_ref()
                    )
                })?;
                parsed.wait_pid = Some(pid);
            }
            "--purge-data" => parsed.purge_data = true,
            "--smoke-test" => parsed.smoke_test = true,
            "--help" | "-h" => parsed.help = true,
            "--input-dir" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --input-dir\n{USAGE}"))?;
                parsed.input_dir = Some(PathBuf::from(v.as_ref()));
            }
            "--out" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --out\n{USAGE}"))?;
                parsed.out_path = Some(PathBuf::from(v.as_ref()));
            }
            "--package" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --package\n{USAGE}"))?;
                parsed.package_path = Some(PathBuf::from(v.as_ref()));
            }
            "--install-dir" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --install-dir\n{USAGE}"))?;
                parsed.install_dir = Some(PathBuf::from(v.as_ref()));
            }
            "--min-compatible-version" => {
                let v = iter.next().ok_or_else(|| {
                    anyhow::anyhow!("missing value for --min-compatible-version\n{USAGE}")
                })?;
                parsed.min_compatible_version = Some(v.as_ref().to_owned());
            }
            "--allowed-sid" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --allowed-sid\n{USAGE}"))?;
                parsed.allowed_sid = Some(v.as_ref().to_owned());
            }
            "--scope" => {
                let v = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --scope\n{USAGE}"))?;
                let scope = InstallScope::parse(v.as_ref()).ok_or_else(|| {
                    anyhow::anyhow!(
                        "invalid --scope {:?}: expected user or system\n{USAGE}",
                        v.as_ref()
                    )
                })?;
                parsed.scope = Some(scope);
            }
            "--version" => {
                if parsed.pack {
                    let v = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("missing value for --version\n{USAGE}"))?;
                    parsed.version_value = Some(v.as_ref().to_owned());
                } else {
                    parsed.print_version = true;
                }
            }
            other => {
                bail!("unknown argument: {other}\n{USAGE}");
            }
        }
    }
    if parsed.replace_existing_service && parsed.skip_service_overwrite {
        bail!("--replace-existing-service and --skip-service-overwrite are mutually exclusive");
    }
    Ok(parsed)
}

fn infer_uninstall_dir(exe_path: &Path, explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return validate_install_dir(&dir);
    }
    let is_uninstall_stub = exe_path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(UNINSTALL_EXE_NAME));
    let has_sibling_manifest = exe_path
        .parent()
        .is_some_and(|p| p.join(MANIFEST_FILENAME).is_file());
    if (is_uninstall_stub || has_sibling_manifest)
        && let Some(parent) = exe_path.parent()
    {
        return validate_install_dir(parent);
    }
    if let Some(found) = detect_existing_installs().into_iter().next() {
        return validate_install_dir(&found.install_dir);
    }
    let default = default_install_dir_for_scope(recommended_scope())
        .ok_or_else(|| anyhow::anyhow!("could not determine default install directory"))?;
    validate_install_dir(&default)
}

fn infer_uninstall_scope(install_dir: &Path, explicit: Option<InstallScope>) -> InstallScope {
    if let Some(scope) = explicit {
        return scope;
    }
    if let Some(found) = detect_existing_installs()
        .into_iter()
        .find(|item| paths_equal_case_insensitive(&item.install_dir, install_dir))
    {
        return found.scope;
    }
    if is_protected_system_path(install_dir) {
        InstallScope::System
    } else {
        InstallScope::User
    }
}

fn run() -> Result<ExitCode> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_args(&raw_args) {
        Ok(c) => c,
        Err(err) => {
            attach_parent_console_if_cli();
            return Err(err);
        }
    };

    if cli.is_cli_mode() {
        attach_parent_console_if_cli();
    }

    if cli.help {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    if cli.print_version {
        println!("nianova-installer {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }

    let exe_path = std::env::current_exe()?;

    if cli.replace_service {
        let install_dir = cli.install_dir.ok_or_else(|| {
            anyhow::anyhow!("--replace-service requires --install-dir <path>\n{USAGE}")
        })?;
        let valid_dir = validate_install_dir(&install_dir)?;
        match replace_staged_indexd_and_reinstall(&valid_dir, cli.allowed_sid.as_deref())? {
            ServiceOpOutcome::Installed => {
                println!("NianovaIndexd service installed and started");
                return Ok(ExitCode::SUCCESS);
            }
            ServiceOpOutcome::Cancelled => bail!("service replacement cancelled"),
            ServiceOpOutcome::Failed(reason) => bail!("{reason}"),
            ServiceOpOutcome::Uninstalled | ServiceOpOutcome::NotInstalled => {
                bail!("unexpected service outcome")
            }
        }
    }

    if cli.pack {
        let input_dir = cli
            .input_dir
            .ok_or_else(|| anyhow::anyhow!("--pack requires --input-dir <dir>\n{USAGE}"))?;
        let out_path = cli
            .out_path
            .ok_or_else(|| anyhow::anyhow!("--pack requires --out <exe>\n{USAGE}"))?;
        let version = cli
            .version_value
            .ok_or_else(|| anyhow::anyhow!("--pack requires --version <semver>\n{USAGE}"))?;
        let summary = pack_installer(
            &exe_path,
            &input_dir,
            &out_path,
            &version,
            cli.min_compatible_version.as_deref(),
        )?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "version": summary.version,
                "min_compatible_version": summary.min_compatible_version,
                "file_count": summary.file_count,
                "uncompressed_bytes": summary.uncompressed_bytes,
                "compressed_bytes": summary.compressed_bytes,
                "total_bytes": summary.total_bytes,
                "payload_sha256": hex_encode(&summary.payload_sha256),
                "out": out_path,
            }))?
        );
        return Ok(ExitCode::SUCCESS);
    }

    if cli.verify {
        let pkg = cli
            .package_path
            .ok_or_else(|| anyhow::anyhow!("--verify requires --package <exe>\n{USAGE}"))?;
        let (trailer, archive) = read_and_verify_archive(&pkg)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "version": archive.version,
                "min_compatible_version": archive.min_compatible_version,
                "file_count": archive.files.len(),
                "payload_offset": trailer.payload_offset,
                "payload_len": trailer.payload_len,
                "payload_sha256": hex_encode(&trailer.payload_sha256),
                "files": archive.files.iter().map(|f| serde_json::json!({
                    "rel_path": f.rel_path,
                    "bytes": f.bytes.len(),
                    "sha256": hex_encode(&f.sha256),
                })).collect::<Vec<_>>(),
            }))?
        );
        return Ok(ExitCode::SUCCESS);
    }

    if cli.silent {
        append_installer_log(&format!(
            "silent installer starting: pid={} exe={} args={raw_args:?}",
            std::process::id(),
            exe_path.display()
        ));
        let scope = cli.scope.unwrap_or_else(|| {
            cli.install_dir
                .as_deref()
                .filter(|d| is_protected_system_path(d))
                .map_or_else(recommended_scope, |_| InstallScope::System)
        });
        let install_dir = match cli.install_dir {
            Some(d) => validate_install_dir(&d)?,
            None => validate_install_dir(
                &default_install_dir_for_scope(scope)
                    .ok_or_else(|| anyhow::anyhow!("could not determine default install dir"))?,
            )?,
        };
        let (_trailer, archive) = read_and_verify_archive(&exe_path)?;
        let existing = detect_install_in_dir(&install_dir, scope);
        let upgrade_kind = classify_upgrade(
            existing.as_ref().map(|e| e.version.as_str()),
            &archive.version,
            archive.min_compatible_version.as_deref(),
        );
        if cli.update_mode
            && matches!(
                upgrade_kind,
                UpgradeKind::IncompatibleMajorOrPolicy { .. } | UpgradeKind::Downgrade { .. }
            )
        {
            eprintln!("error: 检测到不兼容版本或降级安装，请通过安装向导确认");
            append_installer_log(
                "silent update rejected: incompatible version or downgrade (exit 2)",
            );
            return Ok(ExitCode::from(2));
        }
        let service_decision = if cli.no_service {
            ServiceDecision::None
        } else if cli.skip_service_overwrite {
            ServiceDecision::KeepExisting
        } else if cli.replace_existing_service {
            ServiceDecision::Overwrite
        } else if cli.install_service {
            if query_indexd_service().is_some() {
                ServiceDecision::KeepExisting
            } else {
                ServiceDecision::InstallFresh
            }
        } else {
            ServiceDecision::None
        };

        let (tx, rx) = async_channel::unbounded::<WorkerEvent>();
        let opts = InstallOptions {
            exe_path,
            install_dir,
            scope,
            create_desktop_shortcut: !cli.no_shortcuts,
            create_start_menu_shortcut: !cli.no_shortcuts,
            auto_launch: cli.autolaunch,
            install_service: cli.install_service,
            service_decision,
            upgrade_kind,
            uninstall_old_on_incompatible: !cli.update_mode,
            purge_data: cli.purge_data && !cli.update_mode,
            allowed_sid: cli.allowed_sid,
            no_shortcuts: cli.no_shortcuts,
            no_registry: cli.no_registry,
            no_service: cli.no_service,
            update_mode: cli.update_mode,
            wait_pid: cli.wait_pid,
            relaunch: cli.relaunch,
        };
        run_install_worker(opts, &tx);
        while let Ok(ev) = rx.try_recv() {
            match ev {
                WorkerEvent::Progress { percent, step, .. } => {
                    println!("[{percent:5.1}%] {step}");
                }
                WorkerEvent::Done {
                    version,
                    service_note,
                    ..
                } => {
                    println!("Installed Nianova v{version}");
                    if let Some((note, _)) = service_note {
                        println!("Note: {note}");
                        if cli.update_mode {
                            append_installer_log(&format!(
                                "silent install finished with note: {note}"
                            ));
                        }
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                WorkerEvent::Failed(err) => {
                    append_installer_log(&format!("silent install failed: {err}"));
                    bail!("{err}");
                }
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    if cli.silent_uninstall {
        let install_dir = infer_uninstall_dir(&exe_path, cli.install_dir)?;
        let scope = infer_uninstall_scope(&install_dir, cli.scope);
        let (tx, rx) = async_channel::unbounded::<WorkerEvent>();
        let opts = UninstallOptions {
            exe_path: exe_path.clone(),
            install_dir: install_dir.clone(),
            scope,
            purge_data: cli.purge_data,
            no_registry: cli.no_registry,
            no_service: cli.no_service,
        };
        run_uninstall_worker(opts, &tx);
        while let Ok(ev) = rx.try_recv() {
            match ev {
                WorkerEvent::Progress { percent, step, .. } => {
                    println!("[{percent:5.1}%] {step}");
                }
                WorkerEvent::Done {
                    service_note,
                    purged_data,
                    ..
                } => {
                    println!("Uninstalled Nianova (purged_data={purged_data})");
                    if let Some((note, _)) = service_note {
                        println!("Note: {note}");
                    }
                    let uninstall_exe = install_dir.join(UNINSTALL_EXE_NAME);
                    if paths_equal_case_insensitive(&exe_path, &uninstall_exe) {
                        let _ = schedule_self_delete(&exe_path, &install_dir);
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                WorkerEvent::Failed(err) => bail!("{err}"),
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    let has_trailer = if cli.has_explicit_mode() {
        false
    } else {
        read_trailer(&exe_path).is_ok_and(|t| t.is_some())
    };
    let has_sibling_manifest = exe_path
        .parent()
        .is_some_and(|p| p.join(MANIFEST_FILENAME).is_file());

    if cli.uninstall
        || should_auto_uninstall(
            cli.has_explicit_mode(),
            &exe_path,
            has_trailer,
            has_sibling_manifest,
        )
    {
        let install_dir = infer_uninstall_dir(&exe_path, cli.install_dir)?;
        let scope = infer_uninstall_scope(&install_dir, cli.scope);
        run_uninstall_gui(exe_path, install_dir, scope);
        return Ok(ExitCode::SUCCESS);
    }

    run_install_gui(exe_path, cli.install_dir, cli.scope, cli.smoke_test);
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            append_installer_log(&format!("installer exited with error: {err:#}"));
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_purge_cli_flag_is_opt_in_even_when_update_is_requested() {
        assert!(!parse_args(["--silent"]).unwrap().purge_data);
        let install = parse_args(["--silent", "--purge-data"]).unwrap();
        assert!(install.silent && install.purge_data && !install.update_mode);
        let update = parse_args(["--silent", "--update", "--purge-data"]).unwrap();
        assert!(update.silent && update.purge_data && update.update_mode);
    }

    #[test]
    fn parse_cli_flags_pack_and_silent() {
        let pack = parse_args([
            "--pack",
            "--input-dir",
            "dist",
            "--out",
            "setup.exe",
            "--version",
            "0.2.0",
            "--min-compatible-version",
            "0.1.0",
        ])
        .unwrap();
        assert!(pack.pack);
        assert_eq!(pack.version_value.as_deref(), Some("0.2.0"));
        assert_eq!(pack.min_compatible_version.as_deref(), Some("0.1.0"));
        assert!(!pack.print_version);

        let ver = parse_args(["--version"]).unwrap();
        assert!(ver.print_version);

        let silent = parse_args([
            "--silent",
            "--install-dir",
            r"C:\Temp\nl",
            "--scope",
            "system",
            "--no-shortcuts",
            "--no-registry",
            "--no-service",
            "--autolaunch",
            "--allowed-sid",
            "S-1-5-21-1-2-3-1001",
            "--replace-existing-service",
        ])
        .unwrap();
        assert!(silent.silent && silent.no_shortcuts && silent.no_registry && silent.no_service);
        assert!(silent.autolaunch);
        assert_eq!(silent.scope, Some(InstallScope::System));
        assert_eq!(silent.allowed_sid.as_deref(), Some("S-1-5-21-1-2-3-1001"));
        assert!(silent.replace_existing_service);

        let replace = parse_args([
            "--replace-service",
            "--install-dir",
            r"C:\Program Files\nianova",
        ])
        .unwrap();
        assert!(replace.replace_service);
        assert!(replace.has_explicit_mode());

        assert!(parse_args(["--replace-existing-service", "--skip-service-overwrite"]).is_err());
        assert!(parse_args(["--scope", "global"]).is_err());

        let update = parse_args([
            "--silent",
            "--update",
            "--wait-pid",
            "12345",
            "--relaunch",
            "--replace-existing-service",
        ])
        .unwrap();
        assert!(update.silent && update.update_mode && update.relaunch);
        assert_eq!(update.wait_pid, Some(12345));
        assert!(update.replace_existing_service);
        assert!(!update.install_service);
        assert!(parse_args(["--wait-pid", "abc"]).is_err());

        assert!(crate::ui::should_replace_existing_service(
            false,
            true,
            ServiceDecision::Overwrite
        ));
        assert!(!crate::ui::should_replace_existing_service(
            true,
            true,
            ServiceDecision::Overwrite
        ));
        assert!(!crate::ui::should_replace_existing_service(
            false,
            false,
            ServiceDecision::Overwrite
        ));
        assert!(!crate::ui::should_replace_existing_service(
            false,
            true,
            ServiceDecision::KeepExisting
        ));
    }

    #[test]
    fn should_auto_uninstall_covers_stub_and_manifest_modes() {
        assert!(should_auto_uninstall(
            false,
            Path::new(r"C:\Program Files\nianova\uninstall.exe"),
            false,
            false
        ));
        assert!(should_auto_uninstall(
            false,
            Path::new(r"C:\Users\demo\AppData\Local\Programs\nianova\UNINSTALL.EXE"),
            true,
            false
        ));
        assert!(should_auto_uninstall(
            false,
            Path::new(r"C:\Users\demo\AppData\Local\Programs\nianova\nianova-installer.exe"),
            false,
            true
        ));
        assert!(!should_auto_uninstall(
            false,
            Path::new(r"C:\Downloads\NianovaSetup.exe"),
            true,
            true
        ));
        assert!(!should_auto_uninstall(
            false,
            Path::new(r"C:\Downloads\NianovaSetup.exe"),
            true,
            false
        ));
        for flag in [
            "--pack",
            "--verify",
            "--smoke-test",
            "--silent",
            "--uninstall",
            "--replace-service",
            "--help",
            "--version",
        ] {
            let cli = parse_args([flag]).unwrap();
            assert!(cli.has_explicit_mode(), "expected explicit mode for {flag}");
            assert!(!should_auto_uninstall(
                cli.has_explicit_mode(),
                Path::new(r"C:\Program Files\nianova\uninstall.exe"),
                false,
                true
            ));
        }
    }
}
