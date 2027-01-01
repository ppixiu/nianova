use crate::LauncherApp;

fn shell_item(
    install_dir: Option<&str>,
    target_path: Option<&str>,
) -> nianova_ext_sdk::SearchResultItem {
    LauncherApp::Shell {
        aumid: "Contoso.Package_123!App".to_owned(),
        display_name: "Contoso App".to_owned(),
        activity_ts: 42,
        install_dir: install_dir.map(str::to_owned),
        target_path: target_path.map(str::to_owned),
    }
    .item(777)
}

#[test]
fn shell_launcher_item_prefers_target_parent_then_install_dir_then_system_label() {
    // 1) target_path parent wins over install_dir.
    let item = shell_item(
        Some(r"C:\Program Files\Contoso"),
        Some(r"C:\Program Files\Contoso\bin\app.exe"),
    );
    assert_eq!(item.subtitle, r"C:\Program Files\Contoso\bin");
    assert_eq!(item.id, "shell-app:contoso.package_123!app");
    assert_eq!(item.title, "Contoso App");
    assert_eq!(item.score, 777);
    assert_eq!(item.source_name, "应用程序");
    assert!(item.file_entry.is_none());
    assert!(item.command_id.is_none());
    assert!(item.placement.is_none());
    assert!(item.secondary_actions.is_empty());

    // 2) Fallback to install_dir when target_path is None or has an empty parent.
    for bad_target in [None, Some("app.exe"), Some("")] {
        let item = shell_item(Some(r"C:\Install\Contoso"), bad_target);
        assert_eq!(item.subtitle, r"C:\Install\Contoso");
    }

    // 3) Fallback to "系统应用" when neither provides a usable non-empty directory.
    for (install_dir, target_path) in [
        (None, None),
        (Some(""), None),
        (Some("   "), Some("app.exe")),
        (Some(""), Some("C:\\")),
    ] {
        let item = shell_item(install_dir, target_path);
        assert_eq!(item.subtitle, "系统应用");
        assert!(!item.subtitle.trim().is_empty());
    }
}

#[test]
fn shell_launcher_item_subtitle_is_non_empty_for_root_and_edge_paths() {
    // File directly on drive root: parent is "C:\" which is non-empty.
    let root_item = shell_item(None, Some(r"C:\app.exe"));
    assert_eq!(root_item.subtitle, r"C:\");

    // Trailing-slash install_dir keeps its trimmed non-empty form.
    let install_only = shell_item(Some("  D:\\Apps\\Contoso  "), None);
    assert_eq!(install_only.subtitle, r"D:\Apps\Contoso");

    // Relative target with subdirectory parent yields that parent string (non-empty).
    let rel = shell_item(None, Some(r"sub\app.exe"));
    assert_eq!(rel.subtitle, "sub");

    // Pure filename relative path with whitespace-only install_dir falls back to 系统应用.
    let bare = shell_item(Some("\t"), Some(".\\app.exe"));
    assert!(!bare.subtitle.is_empty());
}
