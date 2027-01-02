//! Phase B2 platform acceptance tests for URL and system tool input validation.

use std::path::{Path, PathBuf};

use nianova_ext_sdk::Result;
use nianova_platform::{FileOpsBackend, PlatformFileOps, ShellLaunchSpec};

struct MinimalFileOps;
impl FileOpsBackend for MinimalFileOps {
    fn open_path(&self, _path: &Path) -> Result<()> {
        Ok(())
    }
    fn reveal_in_explorer(&self, _path: &Path) -> Result<()> {
        Ok(())
    }
    fn move_to_trash(&self, _path: &Path) -> Result<()> {
        Ok(())
    }
    fn rename_path(&self, path: &Path, _new_name: &str) -> Result<PathBuf> {
        Ok(path.to_path_buf())
    }
    fn discover_installed_apps(&self) -> Vec<nianova_ext_sdk::FileEntry> {
        Vec::new()
    }
}

#[test]
fn file_ops_backend_default_method_return_values() {
    let ops = MinimalFileOps;
    assert!(ops.open_path_as_admin(Path::new("a.exe")).is_err());
    assert!(
        ops.open_shell_target(&ShellLaunchSpec {
            target: "ms-settings:bluetooth".into(),
            args: None,
            run_as_admin: false,
        })
        .is_err()
    );
    assert!(ops.launch_shell_app("Aumid!App").is_err());
    assert!(ops.discover_apps(&Default::default()).is_empty());
    assert!(ops.discover_installed_browsers().is_empty());
    assert!(
        ops.open_url_with_browser("https://example.com", None)
            .is_err()
    );
    // Trait default for system_tool_exists returns true for minimal stubs.
    assert!(ops.system_tool_exists("anything.exe"));
}

#[test]
fn windows_open_url_rejects_non_http_and_unsafe_urls_without_launching() {
    let ops = PlatformFileOps;
    let bad_urls = [
        "file:///C:/Windows/System32/cmd.exe",
        "file://localhost/c:/Windows/notepad.exe",
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "vbscript:msgbox(1)",
        "cmd.exe",
        "cmd.exe /c whoami",
        "powershell.exe",
        "",
        "   ",
        "http://",
        "https://",
        "http:///path-only",
        "https://   ",
        "http://\n",
        "https://example.com/path\nwith-newline",
        "https://exa\0mple.com/",
        "https://example.com/\ttab",
        "mailto:test@example.com",
    ];
    for url in bad_urls {
        for exe in [None, Some(Path::new("cmd.exe"))] {
            let res = ops.open_url_with_browser(url, exe);
            assert!(
                res.is_err(),
                "must reject url {url:?} with browser {exe:?}: {res:?}"
            );
        }
    }

    // Non-.exe custom browser executable (even when the file exists) must be rejected before spawn.
    let tmp = tempfile::tempdir().unwrap();
    for name in ["browser.txt", "browser.bat", "browser.cmd"] {
        let p = tmp.path().join(name);
        std::fs::write(&p, b"echo should never run").unwrap();
        assert!(
            ops.open_url_with_browser("https://example.com/", Some(&p))
                .is_err(),
            "non-.exe browser path must be rejected: {p:?}"
        );
    }

    for missing in [
        PathBuf::from("relative-fixture.exe"),
        tmp.path().join("missing.exe"),
    ] {
        assert!(
            ops.open_url_with_browser("https://example.com/", Some(&missing))
                .is_err(),
            "missing browser executable must be rejected: {missing:?}"
        );
    }
}

#[test]
fn windows_system_tool_exists_rejects_path_traversal() {
    let ops = PlatformFileOps;
    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../cmd.exe",
        r"..\cmd.exe",
        r"..\SysWOW64\cmd.exe",
        r"sub\..\..\cmd.exe",
        r"C:\Windows\System32\cmd.exe",
        "c:/windows/system32/cmd.exe",
        "/Windows/System32/cmd.exe",
        r"\Windows\System32\cmd.exe",
        r"\\server\share\tool.exe",
        r"sub\\cmd.exe",
        "cmd.exe\0",
    ] {
        assert!(
            !ops.system_tool_exists(bad),
            "path traversal/absolute must be rejected: {bad:?}"
        );
    }
}
