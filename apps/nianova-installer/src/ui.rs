//! Native `gpui-kit` + `nianova-design` GUI install and uninstall wizards.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, StyledExt as _, Theme, ThemeConfig, label::Label,
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianova_design::{
    DesignPreset, chip, danger_button, design_tokens, ghost_button, init_design_style,
    outlined_card, primary_button, progress_bar, scroll_area, secondary_button, separator,
    status_badge, surface_card, tonal_button,
};

use crate::payload::{
    IndexdExtractMode, STAGED_INDEXD_FILENAME, UpgradeKind, classify_upgrade, estimate_install_kib,
    extract_archive_with_options, extract_stub_to, read_and_verify_archive, read_trailer,
    remove_managed_files, remove_managed_files_excluding,
};
use crate::win::{
    APP_DISPLAY_NAME, APP_EXE_NAME, ExistingInstall, ExistingServiceInfo, INDEXD_EXE_NAME,
    InstallScope, ServiceOpOutcome, UNINSTALL_EXE_NAME, append_installer_log,
    best_effort_purge_machine_mmap_cache, create_shortcut, current_user_sid_string,
    default_data_dir, default_install_dir_for_scope, desktop_shortcut_path,
    detect_existing_installs, detect_install_in_dir, install_or_replace_indexd_service,
    is_elevated, is_protected_system_path, launch_app_de_elevated, path_is_inside_dir,
    paths_equal_case_insensitive, purge_user_data_dir_preserving, query_indexd_service,
    recommended_scope, relaunch_elevated, remove_shortcuts, remove_uninstall_registry,
    requires_elevation_for_dir, schedule_cleanup_temp_installer, schedule_self_delete,
    set_autolaunch, set_window_icon_from_exe, start_menu_shortcut_path,
    stop_indexd_service_and_wait, stop_running_app, uninstall_indexd_service, validate_install_dir,
    wait_for_pid_exit, write_uninstall_registry,
};

const NIANOVA_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/nianova.png");
const NIANOVA_MASCOT_PNG: &[u8] = include_bytes!("../../../assets/mascot/nianova-mascot.png");
const THEME_TEAL_JSON: &str = include_str!("../../../assets/themes/teal.json");

const INSTALL_WIDTH_DP: f32 = 640.0;
const INSTALL_HEIGHT_DP: f32 = 540.0;
const INSTALL_MIN_WIDTH_DP: f32 = 560.0;
const INSTALL_MIN_HEIGHT_DP: f32 = 460.0;

const UNINSTALL_WIDTH_DP: f32 = 560.0;
const UNINSTALL_HEIGHT_DP: f32 = 390.0;
const UNINSTALL_MIN_WIDTH_DP: f32 = 480.0;
const UNINSTALL_MIN_HEIGHT_DP: f32 = 340.0;

static ICON_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();
static MASCOT_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();

fn icon_source() -> ImageSource {
    let img = ICON_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            NIANOVA_ICON_PNG.to_vec(),
        ))
    });
    ImageSource::Image(Arc::clone(img))
}

fn mascot_source() -> ImageSource {
    let img = MASCOT_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            NIANOVA_MASCOT_PNG.to_vec(),
        ))
    });
    ImageSource::Image(Arc::clone(img))
}

fn apply_window_icon(window: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    if let Ok(handle) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::Win32(win32) = handle.as_raw()
    {
        set_window_icon_from_exe(win32.hwnd.get());
    }
}

fn init_theme_and_design(cx: &mut App) {
    gpui_kit::init(cx);
    gpui_kit::component::set_locale("zh-CN");
    init_design_style(DesignPreset::Material3, cx);
    if let Ok(cfg) = serde_json::from_str::<ThemeConfig>(THEME_TEAL_JSON) {
        let cfg = Rc::new(cfg);
        Theme::update(cx, |theme| {
            theme.apply_config(&cfg);
            theme.font_size = px(16.0);
        });
    } else {
        Theme::update(cx, |theme| {
            theme.font_size = px(16.0);
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceDecision {
    None,
    InstallFresh,
    Overwrite,
    KeepExisting,
}

#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub exe_path: PathBuf,
    pub install_dir: PathBuf,
    pub scope: InstallScope,
    pub create_desktop_shortcut: bool,
    pub create_start_menu_shortcut: bool,
    pub auto_launch: bool,
    pub install_service: bool,
    pub service_decision: ServiceDecision,
    pub upgrade_kind: UpgradeKind,
    pub uninstall_old_on_incompatible: bool,
    pub purge_data: bool,
    pub allowed_sid: Option<String>,
    pub no_shortcuts: bool,
    pub no_registry: bool,
    pub no_service: bool,
    pub update_mode: bool,
    pub wait_pid: Option<u32>,
    pub relaunch: bool,
}

pub(crate) fn should_show_purge_old_data_toggle(
    upgrade_kind: &UpgradeKind,
    has_existing_data_dir: bool,
) -> bool {
    match upgrade_kind {
        UpgradeKind::InPlaceUpgrade { .. } | UpgradeKind::Reinstall { .. } => true,
        UpgradeKind::Fresh => has_existing_data_dir,
        UpgradeKind::IncompatibleMajorOrPolicy { .. } | UpgradeKind::Downgrade { .. } => false,
    }
}

pub(crate) fn resolve_install_purge_data(
    upgrade_kind: &UpgradeKind,
    uninstall_old_on_incompatible: bool,
    keep_data_on_incompatible: bool,
    purge_old_data: bool,
    has_existing_data_dir: bool,
) -> bool {
    match upgrade_kind {
        UpgradeKind::IncompatibleMajorOrPolicy { .. } | UpgradeKind::Downgrade { .. } => {
            uninstall_old_on_incompatible && !keep_data_on_incompatible
        }
        UpgradeKind::InPlaceUpgrade { .. } | UpgradeKind::Reinstall { .. } => purge_old_data,
        UpgradeKind::Fresh => has_existing_data_dir && purge_old_data,
    }
}

#[cfg(test)]
mod purge_option_tests {
    use super::{UpgradeKind, resolve_install_purge_data, should_show_purge_old_data_toggle};

    #[test]
    fn install_purge_visibility_and_resolution_cover_all_upgrade_modes() {
        let cases = [
            UpgradeKind::Fresh,
            UpgradeKind::InPlaceUpgrade {
                from: "1.0.0".into(),
                to: "1.1.0".into(),
            },
            UpgradeKind::Reinstall {
                version: "1.0.0".into(),
            },
            UpgradeKind::IncompatibleMajorOrPolicy {
                from: "1.0.0".into(),
                to: "2.0.0".into(),
                reason: "major upgrade".into(),
            },
            UpgradeKind::Downgrade {
                from: "2.0.0".into(),
                to: "1.0.0".into(),
            },
        ];
        for (kind, visibility, purge_with_toggle, purge_on_uninstall) in [
            (&cases[0], [false, true], [false, true], false),
            (&cases[1], [true, true], [true, true], false),
            (&cases[2], [true, true], [true, true], false),
            (&cases[3], [false, false], [false, false], true),
            (&cases[4], [false, false], [false, false], true),
        ] {
            for has_data in [false, true] {
                assert_eq!(
                    should_show_purge_old_data_toggle(kind, has_data),
                    visibility[usize::from(has_data)],
                    "{kind:?}, has_data={has_data}"
                );
                for uninstall in [false, true] {
                    for keep in [false, true] {
                        for opt_in in [false, true] {
                            let expected = (opt_in && purge_with_toggle[usize::from(has_data)])
                                || (purge_on_uninstall && uninstall && !keep);
                            assert_eq!(
                                resolve_install_purge_data(kind, uninstall, keep, opt_in, has_data),
                                expected,
                                "{kind:?}, has_data={has_data}, uninstall={uninstall}, keep={keep}, opt_in={opt_in}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Returns `true` when an existing `NianovaIndexd` service should be overwritten during install.
pub fn should_replace_existing_service(
    no_service: bool,
    has_existing_service: bool,
    decision: ServiceDecision,
) -> bool {
    !no_service && has_existing_service && decision == ServiceDecision::Overwrite
}

#[derive(Clone, Debug)]
pub enum WorkerEvent {
    Progress {
        percent: f32,
        step: String,
        log: Option<String>,
    },
    Done {
        version: String,
        service_note: Option<(String, bool)>,
        purged_data: bool,
    },
    Failed(String),
}

struct InstallOutcome {
    version: String,
    service_note: Option<(String, bool)>,
    purged_data: bool,
}

pub fn run_install_worker(opts: InstallOptions, tx: &async_channel::Sender<WorkerEvent>) {
    let log_diag = |msg: &str| {
        if opts.update_mode {
            append_installer_log(msg);
        }
    };
    let send_progress = |percent: f32, step: &str, log: Option<&str>| {
        let _ = tx.try_send(WorkerEvent::Progress {
            percent,
            step: step.to_owned(),
            log: log.map(str::to_owned),
        });
    };

    log_diag(&format!(
        "install worker starting: install_dir={} scope={} update_mode={} wait_pid={:?} relaunch={} service_decision={:?} upgrade_kind={:?}",
        opts.install_dir.display(),
        opts.scope.as_str(),
        opts.update_mode,
        opts.wait_pid,
        opts.relaunch,
        opts.service_decision,
        opts.upgrade_kind
    ));

    let result = (|| -> Result<InstallOutcome> {
        send_progress(5.0, "正在校验安装目录…", None);
        let install_dir = validate_install_dir(&opts.install_dir)?;

        send_progress(12.0, "正在校验安装包完整性（SHA-256）…", None);
        let (_trailer, archive) = read_and_verify_archive(&opts.exe_path)?;
        let version = archive.version.clone();
        let estimated_kib = estimate_install_kib(&archive);

        let existing_service = if opts.no_service {
            None
        } else {
            query_indexd_service()
        };
        let service_in_target_dir = existing_service
            .as_ref()
            .and_then(|s| s.exe_path.as_deref())
            .is_some_and(|p| path_is_inside_dir(p, &install_dir));

        let is_incompatible_or_downgrade = matches!(
            opts.upgrade_kind,
            UpgradeKind::IncompatibleMajorOrPolicy { .. } | UpgradeKind::Downgrade { .. }
        );
        if opts.update_mode && is_incompatible_or_downgrade {
            bail!("检测到不兼容版本或降级安装，请通过安装向导确认");
        }

        let should_replace_service = should_replace_existing_service(
            opts.no_service,
            existing_service.is_some(),
            opts.service_decision,
        );
        let should_install_fresh_service = opts.install_service
            && !opts.no_service
            && existing_service.is_none()
            && matches!(
                opts.service_decision,
                ServiceDecision::InstallFresh | ServiceDecision::Overwrite | ServiceDecision::None
            );
        let keep_existing_service = existing_service.is_some() && !should_replace_service;

        if let Some(pid) = opts.wait_pid {
            send_progress(20.0, "正在等待现有 Nianova 进程退出…", None);
            log_diag(&format!("waiting up to 45s for PID {pid} to exit"));
            let exited = wait_for_pid_exit(pid, Duration::from_secs(45))?;
            // Allow the kernel image mapping and AV handles on nianova-app.exe to be released.
            std::thread::sleep(Duration::from_millis(150));
            log_diag(&format!(
                "wait_for_pid_exit({pid}) returned exited={exited}"
            ));
            if !exited {
                bail!("等待现有 Nianova 进程退出超时（PID {pid}）");
            }
        } else {
            send_progress(
                20.0,
                "正在关闭运行中的 Nianova…",
                Some("已检测并结束旧进程（如存在）"),
            );
            stop_running_app(APP_EXE_NAME);
            // Give a terminated nianova-app.exe extra time to release SQLite/log handles
            // before purging data (purge itself also retries transient locks).
            std::thread::sleep(Duration::from_millis(300));
        }

        let elevated = is_elevated();
        let indexd_mode = if should_replace_service {
            if elevated {
                send_progress(24.0, "正在停止旧索引服务…", None);
                if stop_indexd_service_and_wait(Duration::from_secs(5)).is_ok() {
                    IndexdExtractMode::Overwrite
                } else {
                    IndexdExtractMode::StageNew
                }
            } else {
                IndexdExtractMode::StageNew
            }
        } else if keep_existing_service && service_in_target_dir {
            IndexdExtractMode::SkipExisting
        } else {
            IndexdExtractMode::Overwrite
        };

        if is_incompatible_or_downgrade && opts.uninstall_old_on_incompatible {
            send_progress(
                28.0,
                "正在卸载旧版本程序文件…",
                Some("检测到破坏性/不兼容旧版本或降级安装，先卸载旧程序文件"),
            );
            let skip_files: &[&str] = if indexd_mode == IndexdExtractMode::Overwrite {
                &[]
            } else {
                &[INDEXD_EXE_NAME]
            };
            let _ = remove_managed_files_excluding(&install_dir, skip_files);
            if !opts.no_shortcuts {
                remove_shortcuts(opts.scope);
            }
            if !opts.no_registry {
                let _ = remove_uninstall_registry(opts.scope);
            }
        }

        let mut purged_data = false;
        if opts.purge_data && !opts.update_mode {
            let step = "正在清除旧版本本地数据…";
            send_progress(32.0, step, None);
            if let Some(data_dir) = default_data_dir() {
                purged_data = purge_user_data_dir_preserving(&data_dir, Some(&opts.exe_path))?;
            }
            if purged_data {
                send_progress(32.0, step, Some("已清除旧版本本地配置与缓存"));
            }
            if elevated {
                best_effort_purge_machine_mmap_cache();
            }
        }

        let file_total = archive.files.len().max(1);
        log_diag(&format!(
            "extracting {} payload files (elevated={elevated}, indexd_mode={indexd_mode:?}) to {}",
            archive.files.len(),
            install_dir.display()
        ));
        extract_archive_with_options(&archive, &install_dir, indexd_mode, |rel, idx, total| {
            let pct = 34.0 + 42.0 * (idx as f32 / file_total as f32);
            let log_msg = if indexd_mode == IndexdExtractMode::StageNew
                && rel.eq_ignore_ascii_case(INDEXD_EXE_NAME)
            {
                format!("已暂存待提权替换：{STAGED_INDEXD_FILENAME}")
            } else if indexd_mode == IndexdExtractMode::SkipExisting
                && rel.eq_ignore_ascii_case(INDEXD_EXE_NAME)
            {
                "保留现有索引服务程序".to_owned()
            } else {
                format!("已释放：{rel}")
            };
            send_progress(
                pct,
                &format!("正在释放文件 ({idx}/{total})：{rel}"),
                Some(&log_msg),
            );
        })?;
        log_diag("payload extraction completed");

        send_progress(79.0, "正在生成卸载程序…", Some("正在写入 uninstall.exe"));
        let uninstall_exe = install_dir.join(UNINSTALL_EXE_NAME);
        extract_stub_to(&opts.exe_path, &uninstall_exe)?;
        log_diag("uninstall.exe stub extracted");

        let app_exe = install_dir.join(APP_EXE_NAME);
        let mut shortcut_warnings: Vec<String> = Vec::new();
        if !opts.no_shortcuts {
            send_progress(84.0, "正在更新快捷方式…", None);
            if opts.create_desktop_shortcut
                && let Some(lnk) = desktop_shortcut_path(opts.scope)
                && (!opts.update_mode || lnk.is_file())
                && let Err(err) =
                    create_shortcut(&lnk, &app_exe, &install_dir, &app_exe, APP_DISPLAY_NAME)
            {
                let warn = format!("桌面快捷方式刷新失败（{}）：{err:#}", lnk.display());
                append_installer_log(&format!("WARN {warn}"));
                if !opts.update_mode {
                    return Err(err);
                }
                shortcut_warnings.push(warn);
            }
            if opts.create_start_menu_shortcut
                && let Some(lnk) = start_menu_shortcut_path(opts.scope)
                && (!opts.update_mode || lnk.is_file())
                && let Err(err) =
                    create_shortcut(&lnk, &app_exe, &install_dir, &app_exe, APP_DISPLAY_NAME)
            {
                let warn = format!("开始菜单快捷方式刷新失败（{}）：{err:#}", lnk.display());
                append_installer_log(&format!("WARN {warn}"));
                if !opts.update_mode {
                    return Err(err);
                }
                shortcut_warnings.push(warn);
            }
        }

        if !opts.no_registry {
            send_progress(90.0, "正在写入系统卸载信息…", None);
            write_uninstall_registry(&install_dir, &version, estimated_kib, opts.scope)?;
            if !opts.update_mode {
                set_autolaunch(&install_dir, opts.auto_launch)?;
            }
        }

        let service_note = if should_replace_service || should_install_fresh_service {
            let prompt_step = if elevated {
                if should_replace_service {
                    "正在更新并启动 Windows 索引服务…"
                } else {
                    "正在安装并启动 Windows 索引服务…"
                }
            } else if should_replace_service {
                "正在替换并启动 Windows 索引服务（请在 UAC 窗口确认）…"
            } else {
                "正在安装并启动 Windows 索引服务（请在 UAC 窗口确认）…"
            };
            send_progress(95.0, prompt_step, None);
            let sid = opts.allowed_sid.clone().or_else(current_user_sid_string);
            match install_or_replace_indexd_service(
                &install_dir,
                should_replace_service,
                sid.as_deref(),
            ) {
                ServiceOpOutcome::Installed => {
                    let msg = if should_replace_service {
                        "Windows 索引服务已覆盖更新并启动"
                    } else {
                        "Windows 索引服务已安装并启动"
                    };
                    Some((msg.to_owned(), false))
                }
                ServiceOpOutcome::Cancelled => {
                    let staged = install_dir.join(STAGED_INDEXD_FILENAME);
                    if staged.is_file() {
                        let _ = std::fs::remove_file(&staged);
                    }
                    Some((
                        if should_replace_service {
                            "主程序已安装，已取消管理员授权，现有索引服务保持不变".to_owned()
                        } else {
                            "主程序已安装，索引服务未安装（已取消授权，将自动使用目录索引模式）"
                                .to_owned()
                        },
                        true,
                    ))
                }
                ServiceOpOutcome::Failed(reason) => Some((
                    if should_replace_service {
                        format!("主程序已安装，覆盖索引服务失败（{reason}）")
                    } else {
                        format!("主程序已安装，索引服务未安装（{reason}，将自动使用目录索引模式）")
                    },
                    true,
                )),
                ServiceOpOutcome::Uninstalled | ServiceOpOutcome::NotInstalled => None,
            }
        } else if opts.install_service && keep_existing_service {
            Some(("已保留现有 Nianova 索引服务".to_owned(), false))
        } else {
            None
        };

        let mut service_note = service_note;
        if !shortcut_warnings.is_empty() {
            let warn = shortcut_warnings.join("；");
            service_note = Some(match service_note {
                Some((prev, _)) => (format!("{prev}；{warn}"), true),
                None => (warn, true),
            });
        }
        log_diag(&format!(
            "service/registry stage finished (service_note={service_note:?})"
        ));
        if opts.relaunch {
            log_diag(&format!(
                "launching de-elevated relaunch for {}",
                app_exe.display()
            ));
            if let Err(err) =
                launch_app_de_elevated(&app_exe, &["--cleanup-update-artifacts".to_owned()])
            {
                let warn = format!("更新已完成，但自动重启失败：{err:#}，请手动启动 Nianova");
                log_diag(&format!("relaunch failed: {err:#}"));
                service_note = Some(match service_note {
                    Some((prev, _)) => (format!("{prev}；{warn}"), true),
                    None => (warn, true),
                });
            } else {
                log_diag("relaunch succeeded");
            }
        }

        send_progress(100.0, "安装完成", Some("所有安装步骤已执行完成"));
        Ok(InstallOutcome {
            version,
            service_note,
            purged_data,
        })
    })();

    match result {
        Ok(InstallOutcome {
            version,
            service_note,
            purged_data,
        }) => {
            let _ = tx.try_send(WorkerEvent::Done {
                version,
                service_note,
                purged_data,
            });
        }
        Err(err) => {
            append_installer_log(&format!(
                "install worker failed (update_mode={}): {err:#}",
                opts.update_mode
            ));
            let _ = tx.try_send(WorkerEvent::Failed(format!("{err:#}")));
        }
    }
}

#[derive(Clone, Debug)]
pub struct UninstallOptions {
    pub exe_path: PathBuf,
    pub install_dir: PathBuf,
    pub scope: InstallScope,
    pub purge_data: bool,
    pub no_registry: bool,
    pub no_service: bool,
}

pub fn run_uninstall_worker(opts: UninstallOptions, tx: &async_channel::Sender<WorkerEvent>) {
    let send_progress = |percent: f32, step: &str, log: Option<&str>| {
        let _ = tx.try_send(WorkerEvent::Progress {
            percent,
            step: step.to_owned(),
            log: log.map(str::to_owned),
        });
    };

    let result = (|| -> Result<(Option<(String, bool)>, bool)> {
        send_progress(15.0, "正在关闭运行中的 Nianova…", None);
        stop_running_app(APP_EXE_NAME);
        std::thread::sleep(Duration::from_millis(300));

        let mut service_note = None;
        if !opts.no_service {
            send_progress(32.0, "正在检查 Windows 索引服务…", None);
            match uninstall_indexd_service(&opts.install_dir) {
                ServiceOpOutcome::Uninstalled => {
                    service_note = Some(("已卸载 Windows 索引服务".to_owned(), false));
                }
                ServiceOpOutcome::Cancelled => {
                    service_note = Some((
                        "已取消卸载索引服务（如需移除请在提权终端执行）".to_owned(),
                        true,
                    ));
                }
                ServiceOpOutcome::Failed(reason) => {
                    service_note = Some((format!("卸载索引服务失败：{reason}"), true));
                }
                ServiceOpOutcome::Installed | ServiceOpOutcome::NotInstalled => {}
            }
        }

        send_progress(50.0, "正在移除快捷方式…", None);
        remove_shortcuts(opts.scope);

        if !opts.no_registry {
            send_progress(65.0, "正在清理注册表项…", None);
            remove_uninstall_registry(opts.scope)?;
            set_autolaunch(&opts.install_dir, false)?;
        }

        send_progress(80.0, "正在删除程序文件…", None);
        let removed = remove_managed_files(&opts.install_dir)?;
        let staged = opts.install_dir.join(STAGED_INDEXD_FILENAME);
        if staged.is_file() {
            let _ = std::fs::remove_file(&staged);
        }
        let uninstall_exe = opts.install_dir.join(UNINSTALL_EXE_NAME);
        if uninstall_exe.is_file() && !paths_equal_case_insensitive(&opts.exe_path, &uninstall_exe)
        {
            let _ = std::fs::remove_file(&uninstall_exe);
        }

        let mut purged_data = false;
        if opts.purge_data {
            send_progress(92.0, "正在清理本地配置与缓存…", None);
            if let Some(data_dir) = default_data_dir() {
                purged_data = purge_user_data_dir_preserving(&data_dir, Some(&opts.exe_path))?;
            }
        }

        send_progress(
            100.0,
            "卸载完成",
            Some(&format!("已移除 {removed} 个程序文件")),
        );
        Ok((service_note, purged_data))
    })();

    match result {
        Ok((service_note, purged_data)) => {
            let _ = tx.try_send(WorkerEvent::Done {
                version: String::new(),
                service_note,
                purged_data,
            });
        }
        Err(err) => {
            let _ = tx.try_send(WorkerEvent::Failed(format!("{err:#}")));
        }
    }
}

/// When the running installer lives inside the default data dir (e.g. downloaded to
/// `cache\updates\` by the in-app updater), schedules best-effort cleanup of its `.exe`
/// after this installer process exits.
fn schedule_temp_installer_cleanup_if_needed(exe_path: &Path) {
    if let Some(data_dir) = default_data_dir()
        && path_is_inside_dir(exe_path, &data_dir)
    {
        let _ = schedule_cleanup_temp_installer(exe_path, &data_dir);
    }
}

enum InstallScreen {
    Welcome,
    ConfirmServiceOverwrite,
    Installing,
    Finished {
        success: bool,
        error: Option<String>,
        service_note: Option<(String, bool)>,
        purged_data: bool,
    },
}

struct InstallWizardView {
    exe_path: PathBuf,
    install_dir: PathBuf,
    scope: InstallScope,
    elevated: bool,
    version: String,
    min_compatible_version: Option<String>,
    has_payload: bool,
    smoke_mode: bool,
    existing_install: Option<ExistingInstall>,
    upgrade_kind: UpgradeKind,
    existing_service: Option<ExistingServiceInfo>,
    service_decision: ServiceDecision,
    uninstall_old_on_incompatible: bool,
    keep_data_on_incompatible: bool,
    purge_old_data: bool,
    has_existing_data_dir: bool,
    create_desktop_shortcut: bool,
    create_start_menu_shortcut: bool,
    auto_launch: bool,
    install_service: bool,
    validation_error: Option<String>,
    elevation_error: Option<String>,
    screen: InstallScreen,
    progress_pct: f32,
    progress_step: String,
    progress_logs: Vec<String>,
}

impl InstallWizardView {
    fn new(
        exe_path: PathBuf,
        override_dir: Option<PathBuf>,
        override_scope: Option<InstallScope>,
        smoke_mode: bool,
        window: &Window,
    ) -> Self {
        apply_window_icon(window);
        let elevated = is_elevated();
        let trailer = read_trailer(&exe_path).ok().flatten();
        let has_payload = trailer.is_some();
        let (version, min_compatible_version) = if smoke_mode {
            (env!("CARGO_PKG_VERSION").to_owned(), None)
        } else if has_payload {
            read_and_verify_archive(&exe_path)
                .map(|(_, a)| (a.version, a.min_compatible_version))
                .unwrap_or_else(|_| (env!("CARGO_PKG_VERSION").to_owned(), None))
        } else {
            (env!("CARGO_PKG_VERSION").to_owned(), None)
        };

        let existing_service = if smoke_mode {
            None
        } else {
            query_indexd_service()
        };
        let existing_installs = if smoke_mode {
            Vec::new()
        } else {
            detect_existing_installs()
        };

        let (install_dir, scope) = if let Some(dir) = override_dir {
            let inferred_scope = override_scope.unwrap_or_else(|| {
                existing_installs
                    .iter()
                    .find(|item| paths_equal_case_insensitive(&item.install_dir, &dir))
                    .map(|item| item.scope)
                    .unwrap_or_else(|| {
                        if is_protected_system_path(&dir) {
                            InstallScope::System
                        } else {
                            recommended_scope()
                        }
                    })
            });
            (dir, inferred_scope)
        } else if let Some(found) = existing_installs.first() {
            (
                found.install_dir.clone(),
                override_scope.unwrap_or(found.scope),
            )
        } else {
            let chosen_scope = override_scope.unwrap_or_else(recommended_scope);
            (
                default_install_dir_for_scope(chosen_scope).unwrap_or_default(),
                chosen_scope,
            )
        };

        let mut view = Self {
            exe_path,
            install_dir,
            scope,
            elevated,
            version,
            min_compatible_version,
            has_payload,
            smoke_mode,
            existing_install: None,
            upgrade_kind: UpgradeKind::Fresh,
            existing_service,
            service_decision: ServiceDecision::None,
            uninstall_old_on_incompatible: true,
            keep_data_on_incompatible: true,
            purge_old_data: false,
            has_existing_data_dir: false,
            create_desktop_shortcut: true,
            create_start_menu_shortcut: true,
            auto_launch: false,
            install_service: false,
            validation_error: None,
            elevation_error: None,
            screen: InstallScreen::Welcome,
            progress_pct: 0.0,
            progress_step: "准备就绪".to_owned(),
            progress_logs: Vec::new(),
        };
        view.refresh_dir_and_upgrade_state(true);
        view
    }

    fn refresh_dir_and_upgrade_state(&mut self, auto_toggle_service: bool) {
        self.validation_error = validate_install_dir(&self.install_dir)
            .err()
            .map(|e| e.to_string());
        self.has_existing_data_dir =
            !self.smoke_mode && default_data_dir().is_some_and(|dir| dir.exists());

        if self.smoke_mode {
            self.existing_install = None;
            self.upgrade_kind = UpgradeKind::Fresh;
            self.purge_old_data = false;
            return;
        }

        let detected = detect_install_in_dir(&self.install_dir, self.scope).or_else(|| {
            detect_existing_installs()
                .into_iter()
                .find(|item| paths_equal_case_insensitive(&item.install_dir, &self.install_dir))
        });

        self.upgrade_kind = classify_upgrade(
            detected.as_ref().map(|e| e.version.as_str()),
            &self.version,
            self.min_compatible_version.as_deref(),
        );
        self.existing_install = detected;
        if !should_show_purge_old_data_toggle(&self.upgrade_kind, self.has_existing_data_dir) {
            self.purge_old_data = false;
        }

        if auto_toggle_service {
            let service_belongs_here = self
                .existing_service
                .as_ref()
                .and_then(|s| s.exe_path.as_deref())
                .is_some_and(|p| path_is_inside_dir(p, &self.install_dir));
            if self.existing_install.is_some() && service_belongs_here {
                self.install_service = true;
            }
        }
    }

    fn needs_elevation_for_current_target(&self) -> bool {
        if self.smoke_mode || self.elevated {
            return false;
        }
        self.scope == InstallScope::System || requires_elevation_for_dir(&self.install_dir)
    }

    fn switch_scope(&mut self, scope: InstallScope, cx: &mut Context<Self>) {
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        if let Some(default_dir) = default_install_dir_for_scope(scope) {
            self.install_dir = default_dir;
        }
        self.elevation_error = None;
        self.refresh_dir_and_upgrade_state(true);
        cx.notify();
    }

    fn trigger_relaunch_elevated(&mut self, cx: &mut Context<Self>) {
        let dir_str = self.install_dir.to_string_lossy().into_owned();
        let args = vec![
            "--install-dir".to_owned(),
            dir_str,
            "--scope".to_owned(),
            self.scope.as_str().to_owned(),
        ];
        match relaunch_elevated(&self.exe_path, &args) {
            Ok(true) => cx.quit(),
            Ok(false) => {
                self.elevation_error = Some(
                    "已取消管理员授权，您也可以切换至「当前用户（免管理员）」目录安装".to_owned(),
                );
                cx.notify();
            }
            Err(err) => {
                self.elevation_error = Some(format!("以管理员身份重启失败：{err:#}"));
                cx.notify();
            }
        }
    }

    fn handle_primary_install_click(&mut self, cx: &mut Context<Self>) {
        if self.smoke_mode {
            self.service_decision = if self.install_service {
                ServiceDecision::InstallFresh
            } else {
                ServiceDecision::None
            };
            self.start_install(cx);
            return;
        }
        if !self.has_payload {
            self.validation_error =
                Some("当前为未打包的安装程序存根，请使用带完整安装包的发布文件".to_owned());
            cx.notify();
            return;
        }
        match validate_install_dir(&self.install_dir) {
            Ok(valid) => {
                self.install_dir = valid;
                self.validation_error = None;
            }
            Err(err) => {
                self.validation_error = Some(err.to_string());
                cx.notify();
                return;
            }
        }

        if self.needs_elevation_for_current_target() {
            self.trigger_relaunch_elevated(cx);
            return;
        }

        if self.install_service && self.existing_service.is_some() {
            self.screen = InstallScreen::ConfirmServiceOverwrite;
            cx.notify();
            return;
        }

        self.service_decision = if self.install_service {
            ServiceDecision::InstallFresh
        } else {
            ServiceDecision::None
        };
        self.start_install(cx);
    }

    fn primary_action_label(&self) -> &'static str {
        match self.upgrade_kind {
            UpgradeKind::Fresh => "立即安装",
            UpgradeKind::InPlaceUpgrade { .. } => "立即升级",
            UpgradeKind::Reinstall { .. } => "重新安装",
            UpgradeKind::IncompatibleMajorOrPolicy { .. } | UpgradeKind::Downgrade { .. } => {
                if self.uninstall_old_on_incompatible {
                    "卸载旧版并安装"
                } else {
                    "直接覆盖安装"
                }
            }
        }
    }

    fn start_install(&mut self, cx: &mut Context<Self>) {
        if self.smoke_mode {
            self.screen = InstallScreen::Installing;
            self.progress_pct = 65.0;
            self.progress_step = "正在释放文件 (smoke)…".to_owned();
            self.progress_logs = vec!["模拟安装进行中".to_owned()];
            cx.notify();
            return;
        }

        self.screen = InstallScreen::Installing;
        self.progress_pct = 2.0;
        self.progress_step = "正在准备安装…".to_owned();
        self.progress_logs.clear();
        cx.notify();

        let (tx, rx) = async_channel::unbounded::<WorkerEvent>();
        let opts = InstallOptions {
            exe_path: self.exe_path.clone(),
            install_dir: self.install_dir.clone(),
            scope: self.scope,
            create_desktop_shortcut: self.create_desktop_shortcut,
            create_start_menu_shortcut: self.create_start_menu_shortcut,
            auto_launch: self.auto_launch,
            install_service: self.install_service,
            service_decision: self.service_decision,
            upgrade_kind: self.upgrade_kind.clone(),
            uninstall_old_on_incompatible: self.uninstall_old_on_incompatible,
            purge_data: resolve_install_purge_data(
                &self.upgrade_kind,
                self.uninstall_old_on_incompatible,
                self.keep_data_on_incompatible,
                self.purge_old_data,
                self.has_existing_data_dir,
            ),
            allowed_sid: None,
            no_shortcuts: false,
            no_registry: false,
            no_service: false,
            update_mode: false,
            wait_pid: None,
            relaunch: false,
        };
        if let Err(err) = std::thread::Builder::new()
            .name("nianova-install-worker".into())
            .spawn(move || run_install_worker(opts, &tx))
        {
            self.screen = InstallScreen::Finished {
                success: false,
                error: Some(format!("无法启动安装后台线程：{err}")),
                service_note: None,
                purged_data: false,
            };
            cx.notify();
            return;
        }

        cx.spawn(async move |weak, cx| {
            while let Ok(ev) = rx.recv().await {
                let keep_going = weak
                    .update(cx, |this, cx| match ev {
                        WorkerEvent::Progress { percent, step, log } => {
                            this.progress_pct = percent.clamp(0.0, 100.0);
                            this.progress_step = step;
                            if let Some(line) = log {
                                this.progress_logs.push(line);
                                if this.progress_logs.len() > 6 {
                                    this.progress_logs.remove(0);
                                }
                            }
                            cx.notify();
                            true
                        }
                        WorkerEvent::Done {
                            version,
                            service_note,
                            purged_data,
                        } => {
                            if !version.is_empty() {
                                this.version = version;
                            }
                            this.progress_pct = 100.0;
                            this.screen = InstallScreen::Finished {
                                success: true,
                                error: None,
                                service_note,
                                purged_data,
                            };
                            cx.notify();
                            false
                        }
                        WorkerEvent::Failed(err) => {
                            this.screen = InstallScreen::Finished {
                                success: false,
                                error: Some(err),
                                service_note: None,
                                purged_data: false,
                            };
                            cx.notify();
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn render_header(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let elev_label = if self.elevated {
            "管理员模式"
        } else {
            "普通用户"
        };
        surface_card(cx).id("install-header-card").child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            img(icon_source())
                                .id("install-header-icon")
                                .w(px(36.0))
                                .h(px(36.0))
                                .flex_shrink_0()
                                .object_fit(ObjectFit::Contain),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    Label::new("Nianova")
                                        .id("install-header-title")
                                        .text_lg()
                                        .font_semibold()
                                        .text_color(theme.foreground),
                                )
                                .child(
                                    Label::new("文件、应用与效率工具，一键即达")
                                        .id("install-header-subtitle")
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .whitespace_normal(),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(status_badge(format!("v{}", self.version), cx))
                        .child(chip(elev_label, self.elevated, cx)),
                ),
        )
    }

    fn render_upgrade_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match &self.upgrade_kind {
            UpgradeKind::Fresh if self.has_existing_data_dir => Some(self.render_purge_card(
                "install-existing-data-card",
                "install-existing-data-text",
                "检测到本机残留旧版本本地数据".to_owned(),
                cx,
            )),
            UpgradeKind::Fresh => None,
            UpgradeKind::InPlaceUpgrade { from, to } => Some(self.render_purge_card(
                "install-upgrade-banner",
                "install-upgrade-banner-text",
                format!("检测到已安装 v{from}，将原位升级至 v{to}"),
                cx,
            )),
            UpgradeKind::Reinstall { version } => Some(self.render_purge_card(
                "install-reinstall-card",
                "install-reinstall-text",
                format!("检测到已安装相同版本 v{version}，将重新安装"),
                cx,
            )),
            UpgradeKind::IncompatibleMajorOrPolicy { from, to, reason } => {
                let text = format!(
                    "检测到当前已安装版本 v{from} 遇到破坏性/不兼容更新（{reason}），建议先卸载旧版本再安装 v{to}"
                );
                Some(self.render_incompatible_card(
                    "incompatible-upgrade-card",
                    "incompatible-upgrade-text",
                    text,
                    cx,
                ))
            }
            UpgradeKind::Downgrade { from, to } => {
                let text = format!("检测到已安装更高版本 v{from}，将先卸载旧版本再降级安装 v{to}");
                Some(self.render_incompatible_card(
                    "downgrade-upgrade-card",
                    "downgrade-upgrade-text",
                    text,
                    cx,
                ))
            }
        }
    }

    fn render_purge_card(
        &self,
        card_id: &'static str,
        text_id: &'static str,
        summary: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let warning = theme.warning;
        let foreground = theme.foreground;
        let accent_style = match (&self.upgrade_kind, self.purge_old_data) {
            (_, true) => Some((warning.opacity(0.10), warning.opacity(0.35))),
            (UpgradeKind::InPlaceUpgrade { .. }, false) => {
                Some((theme.accent.opacity(0.45), theme.primary.opacity(0.35)))
            }
            _ => None,
        };
        let data_notice = if self.purge_old_data {
            "将在安装前清除旧版本本地数据并重新初始化"
        } else {
            "保留全部个人数据与配置"
        };

        outlined_card(cx)
            .id(card_id)
            .when_some(accent_style, |card, (bg, border)| {
                let tokens = design_tokens(cx);
                card.content_style(
                    StyleRefinement::default()
                        .rounded(px(tokens.card_radius))
                        .p(px(tokens.card_padding))
                        .gap(px(tokens.card_gap))
                        .bg(bg)
                        .border_color(border),
                )
            })
            .child(
                Label::new(format!("{summary}（{data_notice}）"))
                    .id(text_id)
                    .text_sm()
                    .font_medium()
                    .text_color(if self.purge_old_data {
                        warning
                    } else {
                        foreground
                    })
                    .whitespace_normal(),
            )
            .child(nianova_design::setting_row(
                "opt-purge-old-data",
                "清除旧版本本地数据",
                Some("默认关闭（保留个人配置、剪贴板历史与索引规则）；开启后将在安装前清空本地数据并重新初始化".into()),
                Switch::new("switch-purge-old-data")
                    .checked(self.purge_old_data)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.purge_old_data = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .into_any_element()
    }

    fn render_incompatible_card(
        &self,
        card_id: &'static str,
        text_id: &'static str,
        text: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let danger = theme.danger;
        div()
            .id(card_id)
            .px_3()
            .py_2p5()
            .rounded(px(12.0))
            .bg(danger.opacity(0.08))
            .border_1()
            .border_color(danger.opacity(0.35))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                Label::new(text)
                    .id(text_id)
                    .text_sm()
                    .font_medium()
                    .text_color(danger)
                    .whitespace_normal(),
            )
            .child(nianova_design::setting_row(
                "opt-uninstall-old-version",
                "先卸载旧版本程序文件（推荐）",
                Some("检测到破坏性更新时默认开启，避免旧程序残留冲突".into()),
                Switch::new("switch-uninstall-old-version")
                    .checked(self.uninstall_old_on_incompatible)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.uninstall_old_on_incompatible = *checked;
                        if !*checked {
                            this.keep_data_on_incompatible = true;
                        }
                        cx.notify();
                    })),
                cx,
            ))
            .child(nianova_design::setting_row(
                "opt-keep-personal-data",
                "保留个人数据",
                Some("默认开启，保留个人配置、剪贴板历史与索引缓存；关闭后将在卸载旧版时清空本地数据".into()),
                Switch::new("switch-keep-personal-data")
                    .disabled(!self.uninstall_old_on_incompatible)
                    .checked(self.keep_data_on_incompatible)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.keep_data_on_incompatible = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .into_any_element()
    }

    fn render_welcome(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let warning = theme.warning;
        let install_dir_text = self.install_dir.to_string_lossy().into_owned();
        let can_install = self.smoke_mode || (self.has_payload && self.validation_error.is_none());
        let needs_elevation = self.needs_elevation_for_current_target();
        let primary_label = self.primary_action_label();

        let service_desc = {
            let mut text = if self.elevated {
                "安装后将自动注册并启动 NTFS/USN 索引服务".to_owned()
            } else {
                "将先安装主程序，再单独请求管理员权限注册服务".to_owned()
            };
            if let Some(svc) = &self.existing_service {
                let svc_path = svc
                    .exe_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "未知路径".to_owned());
                text.push_str(&format!("\n检测到已有 Nianova 索引服务：{svc_path}"));
            }
            text
        };

        let mut error_banner = None;
        if let Some(ref msg) = self.validation_error {
            error_banner = Some(msg.clone());
        } else if !self.has_payload && !self.smoke_mode {
            error_banner =
                Some("当前为未打包的安装程序存根，请使用带完整安装包的发布文件".to_owned());
        } else if let Some(ref msg) = self.elevation_error {
            error_banner = Some(msg.clone());
        }

        let upgrade_card = self.render_upgrade_card(cx);

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_header(cx))
            .child(
                scroll_area("install-welcome-scroll").child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .pr_1()
                        .when_some(upgrade_card, |el, card| el.child(card))
                        .child(
                            outlined_card(cx).id("install-hero-card").child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        img(mascot_source())
                                            .id("install-welcome-mascot")
                                            .w(px(52.0))
                                            .h(px(52.0))
                                            .flex_shrink_0()
                                            .object_fit(ObjectFit::Contain),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        Label::new("安装范围")
                                                            .id("install-scope-title")
                                                            .text_sm()
                                                            .font_medium()
                                                            .text_color(fg),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_wrap()
                                                            .items_center()
                                                            .gap_1p5()
                                                            .child(
                                                                div()
                                                                    .id("scope-user-btn")
                                                                    .cursor_pointer()
                                                                    .on_click(cx.listener(
                                                                        |this, _, _, cx| {
                                                                            this.switch_scope(
                                                                                InstallScope::User,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(chip(
                                                                        "当前用户（免管理员）",
                                                                        self.scope
                                                                            == InstallScope::User,
                                                                        cx,
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id("scope-system-btn")
                                                                    .cursor_pointer()
                                                                    .on_click(cx.listener(
                                                                        |this, _, _, cx| {
                                                                            this.switch_scope(
                                                                                InstallScope::System,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    ))
                                                                    .child(chip(
                                                                        "所有用户（系统目录）",
                                                                        self.scope
                                                                            == InstallScope::System,
                                                                        cx,
                                                                    )),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_1()
                                                    .child(
                                                        Label::new("安装位置")
                                                            .id("install-path-label-title")
                                                            .text_sm()
                                                            .font_medium()
                                                            .text_color(fg),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_wrap()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_2()
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w(px(180.0))
                                                                    .child(
                                                                        Label::new(install_dir_text)
                                                                            .id("install-path-value")
                                                                            .text_sm()
                                                                            .text_color(muted)
                                                                            .whitespace_normal(),
                                                                    ),
                                                            )
                                                            .child(
                                                                div().flex_shrink_0().child(
                                                                    secondary_button(
                                                                        "install-browse-btn",
                                                                        "浏览…",
                                                                        cx,
                                                                    )
                                                                    .on_click(cx.listener(
                                                                        |_, _, _, cx| {
                                                                            let rx =
                                                                                cx.prompt_for_paths(
                                                                                    PathPromptOptions {
                                                                                        files: false,
                                                                                        directories: true,
                                                                                        multiple: false,
                                                                                        prompt: Some(
                                                                                            "选择安装目录"
                                                                                                .into(),
                                                                                        ),
                                                                                    },
                                                                                );
                                                                            cx.spawn(
                                                                                async move |weak, cx| {
                                                                                    let Ok(Ok(Some(
                                                                                        paths,
                                                                                    ))) = rx.await
                                                                                    else {
                                                                                        return;
                                                                                    };
                                                                                    let Some(picked) =
                                                                                        paths
                                                                                            .into_iter()
                                                                                            .next()
                                                                                    else {
                                                                                        return;
                                                                                    };
                                                                                    let _ = weak.update(
                                                                                        cx,
                                                                                        |this, cx| {
                                                                                            this.install_dir =
                                                                                                picked;
                                                                                            this.elevation_error =
                                                                                                None;
                                                                                            this.refresh_dir_and_upgrade_state(
                                                                                                true,
                                                                                            );
                                                                                            cx.notify();
                                                                                        },
                                                                                    );
                                                                                },
                                                                            )
                                                                            .detach();
                                                                        },
                                                                    )),
                                                                ),
                                                            ),
                                                    ),
                                            ),
                                    ),
                            ),
                        )
                        .when(needs_elevation, |el| {
                            el.child(
                                div()
                                    .id("install-elevation-notice")
                                    .px_3()
                                    .py_2()
                                    .rounded(px(10.0))
                                    .bg(warning.opacity(0.10))
                                    .border_1()
                                    .border_color(warning.opacity(0.35))
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(180.0))
                                            .child(
                                                Label::new("当前目录需要管理员权限")
                                                    .id("install-elevation-text")
                                                    .text_sm()
                                                    .text_color(warning)
                                                    .whitespace_normal(),
                                            ),
                                    )
                                    .child(
                                        div().flex_shrink_0().child(
                                            tonal_button(
                                                "install-elevate-btn",
                                                "以管理员身份重启",
                                                cx,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.trigger_relaunch_elevated(cx);
                                            })),
                                        ),
                                    ),
                            )
                        })
                        .child(
                            surface_card(cx)
                                .id("install-options-card")
                                .child(nianova_design::setting_row(
                                    "opt-desktop-shortcut",
                                    "创建桌面快捷方式",
                                    None,
                                    Switch::new("switch-desktop-shortcut")
                                        .checked(self.create_desktop_shortcut)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.create_desktop_shortcut = *checked;
                                            cx.notify();
                                        })),
                                    cx,
                                ))
                                .child(nianova_design::setting_row(
                                    "opt-start-menu-shortcut",
                                    "创建开始菜单快捷方式",
                                    None,
                                    Switch::new("switch-start-menu-shortcut")
                                        .checked(self.create_start_menu_shortcut)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.create_start_menu_shortcut = *checked;
                                            cx.notify();
                                        })),
                                    cx,
                                ))
                                .child(nianova_design::setting_row(
                                    "opt-auto-launch",
                                    "开机自动启动",
                                    None,
                                    Switch::new("switch-auto-launch")
                                        .checked(self.auto_launch)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.auto_launch = *checked;
                                            cx.notify();
                                        })),
                                    cx,
                                ))
                                .child(nianova_design::setting_row(
                                    "opt-install-service",
                                    "安装 Windows 索引服务（可选）",
                                    Some(service_desc.into()),
                                    Switch::new("switch-install-service")
                                        .checked(self.install_service)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.install_service = *checked;
                                            cx.notify();
                                        })),
                                    cx,
                                )),
                        )
                        .when_some(error_banner, |el, msg| {
                            el.child(
                                div()
                                    .id("install-validation-banner")
                                    .px_3()
                                    .py_2()
                                    .rounded(px(10.0))
                                    .bg(danger.opacity(0.10))
                                    .border_1()
                                    .border_color(danger.opacity(0.35))
                                    .child(
                                        Label::new(msg)
                                            .id("install-validation-text")
                                            .text_sm()
                                            .text_color(danger)
                                            .whitespace_normal(),
                                    ),
                            )
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(separator())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                ghost_button("install-cancel-btn", "取消", cx).on_click(
                                    |_, _, cx| {
                                        cx.quit();
                                    },
                                ),
                            )
                            .child(
                                primary_button("install-start-btn", primary_label, cx)
                                    .disabled(!can_install)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handle_primary_install_click(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_confirm_service_overwrite(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let svc_path = self
            .existing_service
            .as_ref()
            .and_then(|s| s.exe_path.as_ref())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "未知路径".to_owned());
        let is_running = self.existing_service.as_ref().is_some_and(|s| s.is_running);

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_header(cx))
            .child(
                scroll_area("svc-overwrite-scroll").child(
                    div()
                        .w_full()
                        .min_h_full()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .pr_1()
                        .child(
                            surface_card(cx).id("svc-overwrite-card").child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .py_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                Label::new("确认覆盖现有索引服务")
                                                    .id("svc-overwrite-title")
                                                    .text_lg()
                                                    .font_semibold()
                                                    .text_color(theme.foreground),
                                            )
                                            .child(status_badge(
                                                if is_running { "运行中" } else { "已停止" },
                                                cx,
                                            )),
                                    )
                                    .child(
                                        Label::new(
                                            "系统已存在 Nianova 索引服务，是否覆盖安装为新版本？",
                                        )
                                        .id("svc-overwrite-question")
                                        .text_sm()
                                        .text_color(theme.foreground)
                                        .whitespace_normal(),
                                    )
                                    .child(
                                        outlined_card(cx).id("svc-overwrite-detail-card").child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap_1()
                                                .child(
                                                    Label::new("当前服务路径")
                                                        .id("svc-overwrite-path-label")
                                                        .text_sm()
                                                        .font_medium()
                                                        .text_color(theme.foreground),
                                                )
                                                .child(
                                                    Label::new(svc_path)
                                                        .id("svc-overwrite-path-value")
                                                        .text_sm()
                                                        .text_color(theme.muted_foreground)
                                                        .whitespace_normal(),
                                                ),
                                        ),
                                    )
                                    .when(!self.elevated, |el| {
                                        el.child(
                                            Label::new(
                                                "将在主程序安装完成后，通过一次管理员授权自动停止旧服务、替换服务程序并启动新服务。",
                                            )
                                            .id("svc-overwrite-uac-note")
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .whitespace_normal(),
                                        )
                                    }),
                            ),
                        ),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(separator())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                ghost_button("svc-overwrite-back-btn", "返回", cx).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.screen = InstallScreen::Welcome;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        secondary_button(
                                            "svc-overwrite-keep-btn",
                                            "保留现有服务",
                                            cx,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.service_decision = ServiceDecision::KeepExisting;
                                            this.start_install(cx);
                                        })),
                                    )
                                    .child(
                                        primary_button(
                                            "svc-overwrite-confirm-btn",
                                            "覆盖安装服务",
                                            cx,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.service_decision = ServiceDecision::Overwrite;
                                            this.start_install(cx);
                                        })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_installing(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let pct_text = format!("{:.0}%", self.progress_pct.clamp(0.0, 100.0));
        let log_summary = if self.progress_logs.is_empty() {
            "正在校验并写入程序文件…".to_owned()
        } else {
            self.progress_logs.join("\n")
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_header(cx))
            .child(
                scroll_area("install-progress-scroll").child(
                    div()
                        .w_full()
                        .min_h_full()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .pr_1()
                        .child(
                            surface_card(cx).id("install-progress-card").child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap_3()
                                    .py_4()
                                    .child(
                                        img(mascot_source())
                                            .id("install-progress-mascot")
                                            .w(px(72.0))
                                            .h(px(72.0))
                                            .object_fit(ObjectFit::Contain),
                                    )
                                    .child(
                                        Label::new(self.progress_step.clone())
                                            .id("install-progress-step")
                                            .text_base()
                                            .font_medium()
                                            .text_color(theme.foreground),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .flex_col()
                                            .gap_1p5()
                                            .child(progress_bar(
                                                "install-progress",
                                                self.progress_pct,
                                            ))
                                            .child(
                                                div().w_full().flex().justify_end().child(
                                                    Label::new(pct_text)
                                                        .id("install-progress-pct")
                                                        .text_sm()
                                                        .text_color(theme.muted_foreground),
                                                ),
                                            ),
                                    )
                                    .child(
                                        div().w_full().child(
                                            Label::new(log_summary)
                                                .id("install-progress-log")
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .whitespace_normal(),
                                        ),
                                    ),
                            ),
                        ),
                ),
            )
            .child(
                div().flex().justify_center().child(
                    Label::new("安装过程中请勿关闭此窗口")
                        .id("install-progress-hint")
                        .text_sm()
                        .text_color(theme.muted_foreground),
                ),
            )
            .into_any_element()
    }

    fn render_finished(
        &self,
        success: bool,
        error: Option<&str>,
        service_note: Option<&(String, bool)>,
        purged_data: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let install_dir = self.install_dir.clone();
        let install_dir_text = install_dir.to_string_lossy().into_owned();
        let note_text = service_note.map(|(s, _)| s.clone());

        let body = if success {
            surface_card(cx).id("install-done-card").child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .py_5()
                    .child(
                        img(icon_source())
                            .id("install-done-icon")
                            .w(px(56.0))
                            .h(px(56.0))
                            .object_fit(ObjectFit::Contain),
                    )
                    .child(
                        Label::new("安装完成")
                            .id("install-done-title")
                            .text_xl()
                            .font_semibold()
                            .text_color(theme.foreground),
                    )
                    .child(
                        Label::new(format!("已安装至：{install_dir_text}"))
                            .id("install-done-path")
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .whitespace_normal(),
                    )
                    .when(purged_data, |el| {
                        el.child(status_badge("已清除旧版本本地数据", cx))
                    })
                    .when_some(note_text, |el, note| {
                        let is_warn = service_note.is_some_and(|(_, w)| *w);
                        let badge_label = if is_warn {
                            if note.contains("取消") {
                                "已取消服务授权"
                            } else {
                                "索引服务未更新"
                            }
                        } else if note.contains("保留") {
                            "保留现有服务"
                        } else {
                            "索引服务已就绪"
                        };
                        el.child(status_badge(badge_label, cx)).child(
                            Label::new(note)
                                .id("install-done-service-note")
                                .text_sm()
                                .text_color(if is_warn {
                                    theme.warning
                                } else {
                                    theme.muted_foreground
                                })
                                .whitespace_normal(),
                        )
                    }),
            )
        } else {
            surface_card(cx).id("install-error-card").child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .py_4()
                    .child(
                        Label::new("安装未完成")
                            .id("install-error-title")
                            .text_xl()
                            .font_semibold()
                            .text_color(theme.danger),
                    )
                    .child(
                        Label::new(error.unwrap_or("发生未知错误").to_owned())
                            .id("install-error-detail")
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .whitespace_normal(),
                    ),
            )
        };

        let footer = if success {
            let cleanup_exe_for_done = self.exe_path.clone();
            let cleanup_exe_for_launch = self.exe_path.clone();
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap_2()
                .child(secondary_button("install-done-btn", "完成", cx).on_click(
                    move |_, _, cx| {
                        schedule_temp_installer_cleanup_if_needed(&cleanup_exe_for_done);
                        cx.quit();
                    },
                ))
                .child(
                    primary_button("install-launch-btn", "立即启动 Nianova", cx).on_click(
                        move |_, _, cx| {
                            let app_exe = install_dir.join(APP_EXE_NAME);
                            if app_exe.is_file() {
                                let _ = launch_app_de_elevated(&app_exe, &[]);
                            }
                            schedule_temp_installer_cleanup_if_needed(&cleanup_exe_for_launch);
                            cx.quit();
                        },
                    ),
                )
        } else {
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap_2()
                .child(
                    secondary_button("install-close-btn", "关闭", cx).on_click(|_, _, cx| {
                        cx.quit();
                    }),
                )
                .child(
                    primary_button("install-retry-btn", "返回重试", cx).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.screen = InstallScreen::Welcome;
                            cx.notify();
                        },
                    )),
                )
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_header(cx))
            .child(
                scroll_area("install-finished-scroll").child(
                    div()
                        .w_full()
                        .min_h_full()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .pr_1()
                        .child(body),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(separator())
                    .child(footer),
            )
            .into_any_element()
    }
}

impl Render for InstallWizardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().background;
        let content = match &self.screen {
            InstallScreen::Welcome => self.render_welcome(cx),
            InstallScreen::ConfirmServiceOverwrite => self.render_confirm_service_overwrite(cx),
            InstallScreen::Installing => self.render_installing(cx),
            InstallScreen::Finished {
                success,
                error,
                service_note,
                purged_data,
            } => self.render_finished(
                *success,
                error.as_deref(),
                service_note.as_ref(),
                *purged_data,
                cx,
            ),
        };

        div()
            .id("install-wizard-root")
            .role(Role::Dialog)
            .size_full()
            .bg(bg)
            .p_4()
            .child(content)
    }
}

enum UninstallScreen {
    Confirm,
    Uninstalling,
    Finished {
        success: bool,
        error: Option<String>,
        service_note: Option<(String, bool)>,
        purged_data: bool,
    },
}

struct UninstallWizardView {
    exe_path: PathBuf,
    install_dir: PathBuf,
    scope: InstallScope,
    elevated: bool,
    purge_data: bool,
    service_installed: bool,
    elevation_error: Option<String>,
    screen: UninstallScreen,
    progress_pct: f32,
    progress_step: String,
    should_self_delete: bool,
}

impl UninstallWizardView {
    fn new(exe_path: PathBuf, install_dir: PathBuf, scope: InstallScope, window: &Window) -> Self {
        apply_window_icon(window);
        let elevated = is_elevated();
        let service_installed = query_indexd_service().is_some();
        Self {
            exe_path,
            install_dir,
            scope,
            elevated,
            purge_data: false,
            service_installed,
            elevation_error: None,
            screen: UninstallScreen::Confirm,
            progress_pct: 0.0,
            progress_step: "准备卸载…".to_owned(),
            should_self_delete: false,
        }
    }

    fn needs_elevation(&self) -> bool {
        !self.elevated
            && (self.scope == InstallScope::System || requires_elevation_for_dir(&self.install_dir))
    }

    fn relaunch_elevated_uninstall(&mut self, cx: &mut Context<Self>) {
        let args = vec![
            "--uninstall".to_owned(),
            "--install-dir".to_owned(),
            self.install_dir.to_string_lossy().into_owned(),
            "--scope".to_owned(),
            self.scope.as_str().to_owned(),
        ];
        match relaunch_elevated(&self.exe_path, &args) {
            Ok(true) => cx.quit(),
            Ok(false) => {
                self.elevation_error = Some("已取消管理员授权，无法卸载系统级安装".to_owned());
                cx.notify();
            }
            Err(err) => {
                self.elevation_error = Some(format!("以管理员身份启动卸载失败：{err:#}"));
                cx.notify();
            }
        }
    }

    fn start_uninstall(&mut self, cx: &mut Context<Self>) {
        if self.needs_elevation() {
            self.relaunch_elevated_uninstall(cx);
            return;
        }

        self.screen = UninstallScreen::Uninstalling;
        self.progress_pct = 5.0;
        self.progress_step = "正在准备卸载…".to_owned();
        cx.notify();

        let (tx, rx) = async_channel::unbounded::<WorkerEvent>();
        let opts = UninstallOptions {
            exe_path: self.exe_path.clone(),
            install_dir: self.install_dir.clone(),
            scope: self.scope,
            purge_data: self.purge_data,
            no_registry: false,
            no_service: false,
        };
        if let Err(err) = std::thread::Builder::new()
            .name("nianova-uninstall-worker".into())
            .spawn(move || run_uninstall_worker(opts, &tx))
        {
            self.screen = UninstallScreen::Finished {
                success: false,
                error: Some(format!("无法启动卸载后台线程：{err}")),
                service_note: None,
                purged_data: false,
            };
            cx.notify();
            return;
        }

        cx.spawn(async move |weak, cx| {
            while let Ok(ev) = rx.recv().await {
                let keep_going = weak
                    .update(cx, |this, cx| match ev {
                        WorkerEvent::Progress { percent, step, .. } => {
                            this.progress_pct = percent.clamp(0.0, 100.0);
                            this.progress_step = step;
                            cx.notify();
                            true
                        }
                        WorkerEvent::Done {
                            service_note,
                            purged_data,
                            ..
                        } => {
                            let uninstall_exe = this.install_dir.join(UNINSTALL_EXE_NAME);
                            this.should_self_delete =
                                paths_equal_case_insensitive(&this.exe_path, &uninstall_exe);
                            this.progress_pct = 100.0;
                            this.screen = UninstallScreen::Finished {
                                success: true,
                                error: None,
                                service_note,
                                purged_data,
                            };
                            cx.notify();
                            false
                        }
                        WorkerEvent::Failed(err) => {
                            this.screen = UninstallScreen::Finished {
                                success: false,
                                error: Some(err),
                                service_note: None,
                                purged_data: false,
                            };
                            cx.notify();
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn render_header(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let scope_label = match self.scope {
            InstallScope::User => "用户目录",
            InstallScope::System => "系统目录",
        };
        surface_card(cx).id("uninstall-header-card").child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            img(icon_source())
                                .id("uninstall-header-icon")
                                .w(px(36.0))
                                .h(px(36.0))
                                .flex_shrink_0()
                                .object_fit(ObjectFit::Contain),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    Label::new("Nianova")
                                        .id("uninstall-header-title")
                                        .text_lg()
                                        .font_semibold()
                                        .text_color(theme.foreground),
                                )
                                .child(
                                    Label::new("卸载向导")
                                        .id("uninstall-header-subtitle")
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .whitespace_normal(),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(chip(scope_label, self.scope == InstallScope::System, cx))
                        .child(status_badge("卸载", cx)),
                ),
        )
    }

    fn render_confirm(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let target_text = self.install_dir.to_string_lossy().into_owned();
        let service_detected = self.service_installed;
        let needs_elevation = self.needs_elevation();
        let warning = theme.warning;
        let danger = theme.danger;
        let elev_err = self.elevation_error.clone();

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_header(cx))
            .child(
                scroll_area("uninstall-confirm-scroll").child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .pr_1()
                        .child(
                            outlined_card(cx).id("uninstall-target-card").child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        Label::new("目标安装目录")
                                            .id("uninstall-target-title")
                                            .text_sm()
                                            .font_medium()
                                            .text_color(theme.foreground),
                                    )
                                    .child(
                                        Label::new(target_text)
                                            .id("uninstall-target-path")
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .whitespace_normal(),
                                    )
                                    .child(
                                        Label::new("卸载前将自动关闭运行中的 Nianova，仅移除由 Nianova 安装的文件。")
                                            .id("uninstall-target-notice")
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .whitespace_normal(),
                                    ),
                            ),
                        )
                        .when(needs_elevation, |el| {
                            el.child(
                                div()
                                    .id("uninstall-elevation-banner")
                                    .px_3()
                                    .py_2()
                                    .rounded(px(10.0))
                                    .bg(warning.opacity(0.10))
                                    .border_1()
                                    .border_color(warning.opacity(0.35))
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(180.0))
                                            .child(
                                                Label::new("当前为系统级安装，卸载需要管理员权限")
                                                    .id("uninstall-elevation-text")
                                                    .text_sm()
                                                    .text_color(warning)
                                                    .whitespace_normal(),
                                            ),
                                    )
                                    .child(
                                        div().flex_shrink_0().child(
                                            tonal_button(
                                                "uninstall-elevate-btn",
                                                "以管理员身份卸载",
                                                cx,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.relaunch_elevated_uninstall(cx);
                                            })),
                                        ),
                                    ),
                            )
                        })
                        .when(service_detected, |el| {
                            el.child(
                                surface_card(cx).id("uninstall-service-note-card").child(
                                    Label::new(
                                        "检测到已安装 Windows 索引服务（NianovaIndexd），卸载时将一并移除（可能弹出管理员授权确认）。",
                                    )
                                    .id("uninstall-service-note")
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .whitespace_normal(),
                                ),
                            )
                        })
                        .child(
                            surface_card(cx).id("uninstall-options-card").child(
                                nianova_design::setting_row(
                                    "opt-purge-data",
                                    "同时删除本地配置、剪贴板历史与缓存",
                                    Some("默认保留您的个人数据以便日后重装恢复".into()),
                                    Switch::new("switch-purge-data")
                                        .checked(self.purge_data)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.purge_data = *checked;
                                            cx.notify();
                                        })),
                                    cx,
                                ),
                            ),
                        )
                        .when_some(elev_err, |el, msg| {
                            el.child(
                                div()
                                    .id("uninstall-elevation-error")
                                    .px_3()
                                    .py_2()
                                    .rounded(px(10.0))
                                    .bg(danger.opacity(0.10))
                                    .border_1()
                                    .border_color(danger.opacity(0.35))
                                    .child(
                                        Label::new(msg)
                                            .id("uninstall-elevation-error-text")
                                            .text_sm()
                                            .text_color(danger)
                                            .whitespace_normal(),
                                    ),
                            )
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(separator())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                secondary_button("uninstall-cancel-btn", "取消", cx).on_click(
                                    |_, _, cx| {
                                        cx.quit();
                                    },
                                ),
                            )
                            .child(
                                danger_button("uninstall-confirm-btn", "卸载", cx)
                                    .disabled(needs_elevation)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_uninstall(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_uninstalling(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_header(cx))
            .child(
                scroll_area("uninstall-progress-scroll").child(
                    div()
                        .w_full()
                        .min_h_full()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .pr_1()
                        .child(
                            surface_card(cx).id("uninstall-progress-card").child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap_4()
                                    .py_5()
                                    .child(
                                        Label::new(self.progress_step.clone())
                                            .id("uninstall-progress-step")
                                            .text_base()
                                            .font_medium()
                                            .text_color(theme.foreground),
                                    )
                                    .child(div().w_full().child(progress_bar(
                                        "uninstall-progress",
                                        self.progress_pct,
                                    ))),
                            ),
                        ),
                ),
            )
            .child(
                div().flex().justify_center().child(
                    Label::new("卸载过程中请勿关闭此窗口")
                        .id("uninstall-progress-hint")
                        .text_sm()
                        .text_color(theme.muted_foreground),
                ),
            )
            .into_any_element()
    }

    fn render_finished(
        &self,
        success: bool,
        error: Option<&str>,
        service_note: Option<&(String, bool)>,
        purged_data: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let exe_path = self.exe_path.clone();
        let install_dir = self.install_dir.clone();
        let should_self_delete = self.should_self_delete;

        let summary = if purged_data {
            "程序文件与本地个人数据已清理完成。"
        } else {
            "程序文件已移除，本地配置与缓存已保留。"
        };
        let note_text = service_note.map(|(s, _)| s.clone());

        let body = if success {
            surface_card(cx).id("uninstall-done-card").child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .py_5()
                    .child(
                        Label::new("卸载完成")
                            .id("uninstall-done-title")
                            .text_xl()
                            .font_semibold()
                            .text_color(theme.foreground),
                    )
                    .child(
                        Label::new(summary)
                            .id("uninstall-done-summary")
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .whitespace_normal(),
                    )
                    .when_some(note_text, |el, note| {
                        let is_warn = service_note.is_some_and(|(_, w)| *w);
                        el.child(status_badge(
                            if is_warn {
                                "索引服务未移除"
                            } else {
                                "索引服务已移除"
                            },
                            cx,
                        ))
                        .child(
                            Label::new(note)
                                .id("uninstall-done-service-note")
                                .text_sm()
                                .text_color(if is_warn {
                                    theme.warning
                                } else {
                                    theme.muted_foreground
                                })
                                .whitespace_normal(),
                        )
                    }),
            )
        } else {
            surface_card(cx).id("uninstall-error-card").child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .py_4()
                    .child(
                        Label::new("卸载未完成")
                            .id("uninstall-error-title")
                            .text_xl()
                            .font_semibold()
                            .text_color(theme.danger),
                    )
                    .child(
                        Label::new(error.unwrap_or("发生未知错误").to_owned())
                            .id("uninstall-error-detail")
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .whitespace_normal(),
                    ),
            )
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_header(cx))
            .child(
                scroll_area("uninstall-finished-scroll").child(
                    div()
                        .w_full()
                        .min_h_full()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .pr_1()
                        .child(body),
                ),
            )
            .child(div().flex().flex_col().gap_2().child(separator()).child(
                div().flex().justify_end().child(
                    primary_button("uninstall-done-btn", "完成", cx).on_click(move |_, _, cx| {
                        if success && should_self_delete {
                            let _ = schedule_self_delete(&exe_path, &install_dir);
                        }
                        if !should_self_delete {
                            schedule_temp_installer_cleanup_if_needed(&exe_path);
                        }
                        cx.quit();
                    }),
                ),
            ))
            .into_any_element()
    }
}

impl Render for UninstallWizardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().background;
        let content = match &self.screen {
            UninstallScreen::Confirm => self.render_confirm(cx),
            UninstallScreen::Uninstalling => self.render_uninstalling(cx),
            UninstallScreen::Finished {
                success,
                error,
                service_note,
                purged_data,
            } => self.render_finished(
                *success,
                error.as_deref(),
                service_note.as_ref(),
                *purged_data,
                cx,
            ),
        };

        div()
            .id("uninstall-wizard-root")
            .role(Role::Dialog)
            .size_full()
            .bg(bg)
            .p_4()
            .child(content)
    }
}

fn wizard_window_options(
    title: &'static str,
    initial_w: f32,
    initial_h: f32,
    min_w: f32,
    min_h: f32,
    cx: &App,
) -> WindowOptions {
    WindowOptions {
        kind: WindowKind::Normal,
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        focus: true,
        show: true,
        window_background: WindowBackgroundAppearance::Opaque,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        window_min_size: Some(size(px(min_w), px(min_h))),
        window_bounds: Some(WindowBounds::centered(
            None,
            size(px(initial_w), px(initial_h)),
            cx,
        )),
        ..Default::default()
    }
}

fn install_wizard_window_options(cx: &App) -> WindowOptions {
    wizard_window_options(
        "Nianova · 安装向导",
        INSTALL_WIDTH_DP,
        INSTALL_HEIGHT_DP,
        INSTALL_MIN_WIDTH_DP,
        INSTALL_MIN_HEIGHT_DP,
        cx,
    )
}

fn uninstall_wizard_window_options(cx: &App) -> WindowOptions {
    wizard_window_options(
        "Nianova · 卸载向导",
        UNINSTALL_WIDTH_DP,
        UNINSTALL_HEIGHT_DP,
        UNINSTALL_MIN_WIDTH_DP,
        UNINSTALL_MIN_HEIGHT_DP,
        cx,
    )
}

pub fn run_install_gui(
    exe_path: PathBuf,
    override_dir: Option<PathBuf>,
    override_scope: Option<InstallScope>,
    smoke_mode: bool,
) {
    gpui_kit::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            init_theme_and_design(cx);
            let options = install_wizard_window_options(cx);
            cx.spawn(async move |cx| {
                let task = cx.update(|cx| {
                    open_window(options, cx, move |window, cx| {
                        cx.new(|_| {
                            InstallWizardView::new(
                                exe_path,
                                override_dir,
                                override_scope,
                                smoke_mode,
                                window,
                            )
                        })
                    })
                });
                let Ok((win_handle, view)) = task.await else {
                    eprintln!("failed to open installer wizard window");
                    cx.update(|cx| cx.quit());
                    return;
                };

                if smoke_mode {
                    let timer = |ms: u64| cx.background_executor().timer(Duration::from_millis(ms));
                    timer(300).await;
                    cx.update(|cx| {
                        let _ = win_handle.update(cx, |_, _, cx| {
                            view.update(cx, |this, cx| {
                                this.create_desktop_shortcut = false;
                                this.auto_launch = true;
                                this.install_service = true;
                                this.start_install(cx);
                            });
                        });
                    });
                    timer(250).await;
                    cx.update(|cx| {
                        let _ = win_handle.update(cx, |_, _, cx| {
                            view.update(cx, |this, cx| {
                                this.progress_pct = 100.0;
                                this.screen = InstallScreen::Finished {
                                    success: true,
                                    error: None,
                                    service_note: Some((
                                        "主程序已安装，索引服务未安装（将自动使用目录索引模式）"
                                            .to_owned(),
                                        true,
                                    )),
                                    purged_data: false,
                                };
                                cx.notify();
                            });
                        });
                    });
                    timer(250).await;
                    println!("SMOKE: installer wizard complete");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
}

pub fn run_uninstall_gui(exe_path: PathBuf, install_dir: PathBuf, scope: InstallScope) {
    gpui_kit::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            init_theme_and_design(cx);
            let options = uninstall_wizard_window_options(cx);
            cx.spawn(async move |cx| {
                let task = cx.update(|cx| {
                    open_window(options, cx, move |window, cx| {
                        cx.new(|_| UninstallWizardView::new(exe_path, install_dir, scope, window))
                    })
                });
                if task.await.is_err() {
                    eprintln!("failed to open uninstaller wizard window");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
}
