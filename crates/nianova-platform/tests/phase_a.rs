//! Phase A acceptance tests: application deduplication and Shell/elevation FileOps contracts.

use std::path::{Path, PathBuf};

use nianova_ext_sdk::{FileCategory, FileEntry, NianovaError};
use nianova_platform::{
    AppDiscoveryBatch, AppDiscoveryOptions, AppDiscoverySource, AppLaunchTarget, BuiltinAppScope,
    DiscoveredApp, DiscoveredAppTarget, FileOpsBackend, ShellLaunchSpec, merge_app_discovery,
};

fn file_entry(path: &str, name: &str, ext: &str) -> FileEntry {
    FileEntry {
        id: 1,
        name: name.to_owned(),
        path: path.to_owned(),
        parent_dir: Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        extension: ext.to_owned(),
        category: FileCategory::from_extension(ext, false),
        size_bytes: 128,
        modified_ts: 1_700_000_000,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    }
}

fn launch_target(exe: &str, args: Option<&str>) -> Option<AppLaunchTarget> {
    Some(AppLaunchTarget {
        path: PathBuf::from(exe),
        resolved_path: None,
        activity_ts: 0,
        arguments: args.map(str::to_owned),
        size_bytes: 128,
        is_hidden: false,
        is_system: false,
    })
}

fn file_app(path: &str, name: &str, ext: &str, scope: BuiltinAppScope) -> DiscoveredApp {
    let p = PathBuf::from(path);
    let root = p
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    let target = if ext.eq_ignore_ascii_case("exe") {
        launch_target(path, Some(""))
    } else {
        None
    };
    DiscoveredApp {
        target: DiscoveredAppTarget::File(file_entry(path, name, ext)),
        scope,
        root,
        launch_target: target,
        activity_ts: 0,
    }
}

fn lnk_app(lnk_path: &str, root: &str, target_exe: &str, args: Option<&str>) -> DiscoveredApp {
    DiscoveredApp {
        target: DiscoveredAppTarget::File(file_entry(
            lnk_path,
            Path::new(lnk_path).file_stem().unwrap().to_str().unwrap(),
            "lnk",
        )),
        scope: BuiltinAppScope::InstalledApps,
        root: PathBuf::from(root),
        launch_target: launch_target(target_exe, args),
        activity_ts: 0,
    }
}

fn shell_app(
    aumid: &str,
    display_name: &str,
    root: &str,
    target: Option<(&str, Option<&str>)>,
) -> DiscoveredApp {
    DiscoveredApp {
        target: DiscoveredAppTarget::Shell {
            aumid: aumid.to_owned(),
            display_name: display_name.to_owned(),
        },
        scope: BuiltinAppScope::InstalledApps,
        root: PathBuf::from(root),
        launch_target: target.and_then(|(exe, args)| launch_target(exe, args)),
        activity_ts: 0,
    }
}

fn batch(source: AppDiscoverySource, entries: Vec<DiscoveredApp>) -> AppDiscoveryBatch {
    AppDiscoveryBatch {
        source,
        entries,
        complete: true,
    }
}

fn app_keys(apps: &[DiscoveredApp]) -> Vec<String> {
    let mut keys: Vec<String> = apps
        .iter()
        .map(|app| match &app.target {
            DiscoveredAppTarget::File(entry) => entry.path.to_lowercase(),
            DiscoveredAppTarget::Shell { aumid, .. } => format!("shell:{}", aumid.to_lowercase()),
        })
        .collect();
    keys.sort();
    keys
}

#[test]
fn win32_shell_with_empty_or_whitespace_args_dedups_against_lnk_and_bare_exe() {
    let exe = r"C:\Tools\App\app.exe";
    for shell_args in [None, Some(""), Some("   "), Some("\t ")] {
        // Shell + bare exe only (bare exe uses "" to match empty-args Shell).
        let bare = file_app(exe, "app", "exe", BuiltinAppScope::InstalledApps);
        let shell = shell_app(
            "Desktop.App",
            "App",
            r"C:\Tools\App",
            Some((exe, shell_args)),
        );
        let merged = merge_app_discovery(&[batch(
            AppDiscoverySource::AppsFolder,
            vec![shell.clone(), bare],
        )]);
        assert_eq!(
            merged.len(),
            1,
            "Shell with args {shell_args:?} should dedup against bare exe"
        );

        // Shell + .lnk with no arguments -> keeps .lnk and drops the Win32 Shell wrapper.
        let lnk = lnk_app(
            r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\App.lnk",
            r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs",
            exe,
            shell_args.map(|_| ""),
        );
        let merged = merge_app_discovery(&[
            batch(AppDiscoverySource::AppsFolder, vec![shell]),
            batch(AppDiscoverySource::StartMenu(PathBuf::from("x")), vec![lnk]),
        ]);
        assert_eq!(
            app_keys(&merged),
            vec![
                r"c:\users\alice\appdata\roaming\microsoft\windows\start menu\programs\app.lnk"
                    .to_owned()
            ],
            "Shell with args {shell_args:?} should dedup into the .lnk"
        );
    }
}

#[test]
fn win32_shell_with_non_empty_args_keeps_distinct_arg_shortcuts() {
    let exe = r"C:\Tools\App\app.exe";
    let shell = shell_app("Desktop.App", "App", r"C:\Tools\App", Some((exe, Some(""))));
    let profile_a = lnk_app(
        r"C:\Start\ProfileA.lnk",
        r"C:\Start",
        exe,
        Some("--profile=a"),
    );
    let profile_b = lnk_app(
        r"C:\Start\ProfileB.lnk",
        r"C:\Start",
        exe,
        Some("--profile=b"),
    );
    let merged = merge_app_discovery(&[batch(
        AppDiscoverySource::StartMenu(PathBuf::from(r"C:\Start")),
        vec![profile_a.clone(), profile_b.clone(), shell.clone()],
    )]);
    // Distinct --profile args are both kept, and the no-arg Shell is kept too because there is no
    // no-argument shortcut claiming the default launch.
    assert_eq!(merged.len(), 3, "different args must never be merged");

    // Once a no-arg .lnk exists, the no-arg Shell dedups into it while both profile shortcuts survive.
    let default_lnk = lnk_app(r"C:\Start\Default.lnk", r"C:\Start", exe, None);
    let merged_with_default = merge_app_discovery(&[batch(
        AppDiscoverySource::StartMenu(PathBuf::from(r"C:\Start")),
        vec![profile_a, profile_b, default_lnk, shell],
    )]);
    assert_eq!(merged_with_default.len(), 3);
    assert!(merged_with_default.iter().all(|app| app.file().is_some()));
}

#[test]
fn duplicate_lnks_prefer_user_roaming_start_menu_over_programdata() {
    let exe = r"C:\Tools\Editor\editor.exe";
    let program_data = lnk_app(
        r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Editor.lnk",
        r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs",
        exe,
        None,
    );
    let user_roaming = lnk_app(
        r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Editor.lnk",
        r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs",
        exe,
        Some("  "),
    );
    for batches in [
        vec![
            batch(
                AppDiscoverySource::StartMenu(PathBuf::from(r"C:\ProgramData\...")),
                vec![program_data.clone()],
            ),
            batch(
                AppDiscoverySource::StartMenu(PathBuf::from(r"C:\Users\...")),
                vec![user_roaming.clone()],
            ),
        ],
        // Reverse input order: preference must be order-independent.
        vec![
            batch(
                AppDiscoverySource::StartMenu(PathBuf::from(r"C:\Users\...")),
                vec![user_roaming.clone()],
            ),
            batch(
                AppDiscoverySource::StartMenu(PathBuf::from(r"C:\ProgramData\...")),
                vec![program_data.clone()],
            ),
        ],
    ] {
        let merged = merge_app_discovery(&batches);
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].file().unwrap().path,
            r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Editor.lnk"
        );
    }
}

#[test]
fn same_priority_duplicate_lnks_keep_lexicographically_smallest_path() {
    let exe = r"C:\Tools\Editor\editor.exe";
    let root = r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs";
    let a = lnk_app(&format!(r"{root}\A Editor.lnk"), root, exe, Some("--x 1"));
    let b = lnk_app(&format!(r"{root}\B Editor.lnk"), root, exe, Some(" --x 1 "));
    let merged = merge_app_discovery(&[batch(
        AppDiscoverySource::StartMenu(PathBuf::from(root)),
        vec![b, a],
    )]);
    assert_eq!(merged.len(), 1);
    assert!(merged[0].file().unwrap().path.ends_with("A Editor.lnk"));
}

#[test]
fn lnk_without_launch_target_is_not_removed_by_dedup() {
    let root = r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs";
    let lnk1 = DiscoveredApp {
        launch_target: None,
        ..lnk_app(
            &format!(r"{root}\Broken One.lnk"),
            root,
            r"C:\Missing\a.exe",
            None,
        )
    };
    let lnk2 = DiscoveredApp {
        launch_target: None,
        ..lnk_app(
            &format!(r"{root}\Broken Two.lnk"),
            root,
            r"C:\Missing\b.exe",
            None,
        )
    };
    // Same target path on one unresolved entry would be irrelevant; give one a duplicate identity-free
    // target pointing at a real shortcut of another exe to confirm unresolved lnks stay untouched.
    let merged = merge_app_discovery(&[batch(
        AppDiscoverySource::StartMenu(PathBuf::from(root)),
        vec![lnk1, lnk2],
    )]);
    assert_eq!(merged.len(), 2);
}

#[test]
fn uwp_shell_without_target_dedups_system_aliases_case_insensitively() {
    let uwp = shell_app(
        "Contoso.CoolTool_8wekyb3d8bbwe!App",
        "  CoolTool  ",
        r"C:\Program Files\WindowsApps\Contoso.CoolTool_1.0_x64__8wekyb3d8bbwe",
        None,
    );
    let sys32 = file_app(
        r"C:\Windows\System32\cooltool.exe",
        "cooltool",
        "EXE",
        BuiltinAppScope::SystemTools,
    );
    let sysapps = file_app(
        r"C:\Windows\SystemApps\Contoso.CoolTool_cw5n1h2txyewy\CoolTool.EXE",
        "COOLTOOL",
        "exe",
        BuiltinAppScope::InstalledApps,
    );
    let winapps = file_app(
        r"C:\Program Files\WindowsApps\Contoso.CoolTool_1.0_x64\CoolTool.exe",
        "CoolTool",
        "exe",
        BuiltinAppScope::InstalledApps,
    );
    let normal_dir = file_app(
        r"C:\Tools\OtherVendor\CoolTool.exe",
        "CoolTool",
        "exe",
        BuiltinAppScope::InstalledApps,
    );
    let other_ext = file_app(
        r"C:\Windows\System32\CoolTool.txt",
        "CoolTool",
        "txt",
        BuiltinAppScope::SystemTools,
    );

    let merged = merge_app_discovery(&[batch(
        AppDiscoverySource::AppsFolder,
        vec![
            sys32.clone(),
            sysapps.clone(),
            winapps.clone(),
            normal_dir.clone(),
            other_ext.clone(),
            uwp.clone(),
        ],
    )]);
    let keys = app_keys(&merged);
    assert!(keys.contains(&"shell:contoso.cooltool_8wekyb3d8bbwe!app".to_owned()));
    assert!(keys.contains(&normal_dir.file().unwrap().path.to_lowercase()));
    assert!(keys.contains(&other_ext.file().unwrap().path.to_lowercase()));
    assert!(!keys.contains(&sys32.file().unwrap().path.to_lowercase()));
    assert!(!keys.contains(&sysapps.file().unwrap().path.to_lowercase()));
    assert!(!keys.contains(&winapps.file().unwrap().path.to_lowercase()));

    // A UWP Shell WITH an executable launch_target must NOT wipe same-named files by name alone.
    let uwp_with_target = shell_app(
        "Contoso.Other_8wekyb3d8bbwe!App",
        "CoolTool",
        r"C:\Program Files\WindowsApps\Contoso.Other_1.0_x64",
        Some((r"C:\Tools\OtherVendor\CoolTool.exe", Some("--uwp"))),
    );
    let merged2 = merge_app_discovery(&[batch(
        AppDiscoverySource::AppsFolder,
        vec![normal_dir.clone(), uwp_with_target],
    )]);
    assert_eq!(merged2.len(), 2);
}

#[test]
fn uwp_shell_dedups_system_alias_lnk_per_is_system_alias_entry_contract() {
    // `is_system_alias_entry` explicitly includes `.lnk` (exe || lnk) alongside WindowsApps/SystemApps/
    // System32/SystemTools paths, so a system-dir `.lnk` sharing a UWP app's name must dedup into Shell.
    let uwp = shell_app(
        "Contoso.SysAlias_8wekyb3d8bbwe!App",
        "SysAliasTool",
        r"C:\Program Files\WindowsApps\Contoso.SysAlias_1.0_x64__8wekyb3d8bbwe",
        None,
    );
    let sys_lnk = lnk_app(
        r"C:\Windows\System32\SysAliasTool.lnk",
        r"C:\Windows\System32",
        r"C:\Windows\System32\SysAliasToolTarget.exe",
        None,
    );
    let sys_tools_lnk = DiscoveredApp {
        scope: BuiltinAppScope::SystemTools,
        ..lnk_app(
            r"C:\ProgramData\Tools\SysAliasTool.lnk",
            r"C:\ProgramData\Tools",
            r"C:\Windows\System32\SysAliasToolTarget2.exe",
            None,
        )
    };
    let merged = merge_app_discovery(&[batch(
        AppDiscoverySource::AppsFolder,
        vec![uwp, sys_lnk, sys_tools_lnk],
    )]);
    assert_eq!(
        app_keys(&merged),
        vec!["shell:contoso.sysalias_8wekyb3d8bbwe!app".to_owned()],
        "system-directory .lnk with the UWP app's name should be deduplicated into the Shell app"
    );
}

#[test]
fn uwp_merged_system_lnk_does_not_claim_target_away_from_user_lnk() {
    // Even if the system alias .lnk would sort ahead of the user shortcut lexicographically and points
    // at the exact same target + empty args, its UWP merge must not steal `claimed_targets` and cause
    // the non-system user shortcut to be dropped as well.
    let uwp = shell_app(
        "Contoso.ComboTool_8wekyb3d8bbwe!App",
        "ComboTool",
        r"C:\Program Files\WindowsApps\Contoso.ComboTool_1.0_x64",
        None,
    );
    let target_exe = r"C:\Apps\ComboTool\ComboTool.exe";
    let sys_lnk = lnk_app(
        r"C:\Windows\System32\ComboTool.lnk",
        r"C:\Windows\System32",
        target_exe,
        Some(""),
    );
    let user_root = r"E:\StartMenu";
    let user_lnk = lnk_app(
        &format!(r"{user_root}\ComboTool.lnk"),
        user_root,
        target_exe,
        Some("  "),
    );
    let merged = merge_app_discovery(&[batch(
        AppDiscoverySource::AppsFolder,
        vec![sys_lnk, uwp, user_lnk],
    )]);
    assert_eq!(
        app_keys(&merged),
        vec![
            r"e:\startmenu\combotool.lnk".to_owned(),
            "shell:contoso.combotool_8wekyb3d8bbwe!app".to_owned(),
        ]
    );
}

#[test]
fn uwp_merged_system_lnk_does_not_leak_shortcuts_to_delete_bare_exe() {
    // The system alias .lnk points at `BareApp.exe` with no args, but its display stem differs from
    // the bare exe stem (`SysOnlyAlias` vs `BareApp`). Once the system .lnk is merged into UWP, it must
    // not contribute its (target, "") entry to `shortcuts` and wipe the bare executable.
    let uwp = shell_app(
        "Contoso.SysOnlyAlias_8wekyb3d8bbwe!App",
        "SysOnlyAlias",
        r"C:\Program Files\WindowsApps\Contoso.SysOnlyAlias_1.0_x64",
        None,
    );
    let bare_exe_path = r"C:\Apps\Target\BareApp.exe";
    let sys_lnk = lnk_app(
        r"C:\Windows\System32\SysOnlyAlias.lnk",
        r"C:\Windows\System32",
        bare_exe_path,
        Some(""),
    );
    let bare_exe = file_app(
        bare_exe_path,
        "BareApp",
        "exe",
        BuiltinAppScope::InstalledApps,
    );
    let user_root = r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs";
    let user_dev_lnk = lnk_app(
        &format!(r"{user_root}\BareAppDev.lnk"),
        user_root,
        bare_exe_path,
        Some("--dev"),
    );
    let merged = merge_app_discovery(&[batch(
        AppDiscoverySource::AppsFolder,
        vec![sys_lnk, uwp, bare_exe, user_dev_lnk],
    )]);
    let keys = app_keys(&merged);
    assert_eq!(
        keys,
        vec![
            r"c:\apps\target\bareapp.exe".to_owned(),
            r"c:\users\alice\appdata\roaming\microsoft\windows\start menu\programs\bareappdev.lnk"
                .to_owned(),
            "shell:contoso.sysonlyalias_8wekyb3d8bbwe!app".to_owned(),
        ]
    );
}

struct DefaultFileOps;

impl FileOpsBackend for DefaultFileOps {
    fn open_path(&self, _path: &Path) -> nianova_ext_sdk::Result<()> {
        Ok(())
    }

    fn reveal_in_explorer(&self, _path: &Path) -> nianova_ext_sdk::Result<()> {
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
}

#[test]
fn file_ops_backend_default_elevation_and_shell_target_return_errors() {
    let ops = DefaultFileOps;
    assert!(matches!(
        ops.open_path_as_admin(Path::new(r"C:\Tools\app.exe")),
        Err(NianovaError::Platform(_))
    ));
    for run_as_admin in [false, true] {
        let spec = ShellLaunchSpec {
            target: r"C:\Tools\app.exe".to_owned(),
            args: None,
            run_as_admin,
        };
        assert!(matches!(
            ops.open_shell_target(&spec),
            Err(NianovaError::Platform(_))
        ));
    }
}

#[test]
fn windows_file_ops_open_shell_target_rejects_empty_and_whitespace_targets() {
    let ops = nianova_platform::PlatformFileOps;
    for target in ["", "   ", "\t\r\n", " \u{3000} "] {
        for run_as_admin in [false, true] {
            let spec = ShellLaunchSpec {
                target: target.to_owned(),
                args: Some("/c echo should-not-run".to_owned()),
                run_as_admin,
            };
            assert!(
                matches!(
                    ops.open_shell_target(&spec),
                    Err(NianovaError::InvalidInput(_))
                ),
                "expected InvalidInput for target {target:?} (run_as_admin={run_as_admin})"
            );
        }
    }
}

#[test]
fn real_lnk_without_args_normalizes_to_empty_string_and_dedups_bare_exe() {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};

    let temp = tempfile::tempdir().unwrap();
    let bin_dir = temp.path().join("bin");
    let public_start = temp.path().join("ProgramData").join("Start Menu");
    let user_start = temp
        .path()
        .join("AppData")
        .join("Roaming")
        .join("Start Menu");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&public_start).unwrap();
    std::fs::create_dir_all(&user_start).unwrap();
    let exe = bin_dir.join("MyTool.exe");
    std::fs::write(&exe, b"fake exe fixture").unwrap();

    let write_lnk = |dir: &Path, name: &str, args: Option<&str>| {
        let lnk_path = dir.join(format!("{name}.lnk"));
        let wide = |p: &Path| -> Vec<u16> {
            use std::os::windows::ffi::OsStrExt;
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            let target_w = wide(&exe);
            link.SetPath(PCWSTR(target_w.as_ptr())).unwrap();
            let work_w = wide(&bin_dir);
            link.SetWorkingDirectory(PCWSTR(work_w.as_ptr())).unwrap();
            if let Some(args) = args {
                let mut args_w: Vec<u16> = args.encode_utf16().chain(std::iter::once(0)).collect();
                link.SetArguments(PCWSTR(args_w.as_mut_ptr())).unwrap();
            }
            let persist: IPersistFile = link.cast().unwrap();
            let lnk_w = wide(&lnk_path);
            persist.Save(PCWSTR(lnk_w.as_ptr()), true).unwrap();
        }
        lnk_path
    };

    let pub_lnk = write_lnk(&public_start, "MyTool", None);
    let user_lnk = write_lnk(&user_start, "MyTool", None);
    let profile_lnk = write_lnk(&user_start, "MyTool Dev", Some("--profile=dev"));

    let ops = nianova_platform::PlatformFileOps;
    // Discover batches directly via public discover_app_batches (include_registered=false avoids
    // AppsFolder COM enumeration and registry reads).
    let batches = ops.discover_app_batches(
        &AppDiscoveryOptions {
            include_registered: false,
            start_menu: vec![public_start.clone(), user_start.clone()],
            install_roots: vec![bin_dir.clone()],
            system_dir: None,
        },
        &|_| true,
    );
    let merged = merge_app_discovery(&batches);
    let paths: Vec<String> = merged
        .iter()
        .filter_map(|app| app.file().map(|f| f.path.clone()))
        .collect();

    // The two no-arg shortcuts collapse to one (user start menu preferred), bare MyTool.exe is
    // deduplicated by the surviving no-arg shortcut, and --profile=dev stays distinct.
    assert!(
        paths.iter().any(|p| Path::new(p) == profile_lnk),
        "{paths:?}"
    );
    assert!(
        !paths.iter().any(|p| Path::new(p) == exe),
        "bare exe should be removed by no-arg shortcut: {paths:?}"
    );
    let surviving_pub = paths.iter().any(|p| Path::new(p) == pub_lnk);
    let surviving_user = paths.iter().any(|p| Path::new(p) == user_lnk);
    assert!(
        !(surviving_pub && surviving_user),
        "duplicate shortcuts must not both survive: {paths:?}"
    );
    assert!(
        surviving_user,
        "expected user start menu lnk to win: {paths:?}"
    );

    // Verify raw discovery normalized missing PKEY_Link_Arguments to Some("").
    for batch in &batches {
        for app in &batch.entries {
            if let Some(file) = app.file()
                && Path::new(&file.path) == pub_lnk
            {
                assert_eq!(
                    app.launch_target
                        .as_ref()
                        .and_then(|t| t.arguments.as_deref()),
                    Some("")
                );
            }
        }
    }
}
