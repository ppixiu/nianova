//! Phase B2 platform acceptance tests for browser URLs, tool probing and browser discovery.

use std::collections::HashSet;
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

    // Non-existent browser executables (relative `cmd.exe` and absolute missing paths).
    for missing in [
        PathBuf::from("cmd.exe"),
        PathBuf::from("powershell.exe"),
        PathBuf::from("nianova_missing_browser_xyz.exe"),
        PathBuf::from(r"C:\nianova-missing-dir-98765\browser.exe"),
    ] {
        assert!(
            ops.open_url_with_browser("https://example.com/", Some(&missing))
                .is_err(),
            "missing browser executable must be rejected: {missing:?}"
        );
        // Valid http URL is still required even when browser_exe is missing.
        assert!(
            ops.open_url_with_browser("file:///C:/x", Some(&missing))
                .is_err()
        );
    }
}

#[test]
fn windows_system_tool_exists_rejects_traversal_and_probes_real_tools() {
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

    for existing in ["cmd.exe", "rundll32.exe", r"drivers\etc\hosts"] {
        assert!(
            ops.system_tool_exists(existing),
            "expected System32 tool to exist: {existing}"
        );
    }

    assert!(!ops.system_tool_exists("nianova-no-such-tool-q7w9z8.exe"));
    assert!(!ops.system_tool_exists(r"drivers\nianova-missing-dir-q7w9z8\tool.exe"));
}

#[test]
fn windows_discover_installed_browsers_is_deduped_sorted_and_stable() {
    let ops = PlatformFileOps;
    let first = ops.discover_installed_browsers();
    let second = ops.discover_installed_browsers();
    assert_eq!(
        first, second,
        "browser discovery order/content must be stable across calls"
    );

    assert!(
        first.windows(2).all(|w| {
            (w[0].name.to_lowercase().as_str(), w[0].id.as_str())
                <= (w[1].name.to_lowercase().as_str(), w[1].id.as_str())
        }),
        "browsers must be sorted by lowercase name then id: {first:?}"
    );

    let mut paths = HashSet::new();
    let mut ids = HashSet::new();
    for b in &first {
        assert!(
            b.executable
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe")),
            "discovered browser must be .exe: {b:?}"
        );
        assert!(
            b.executable.is_file(),
            "discovered browser must exist: {b:?}"
        );
        let norm = b
            .executable
            .to_string_lossy()
            .replace('/', "\\")
            .to_lowercase();
        assert!(
            paths.insert(norm),
            "duplicate browser executable path: {b:?}"
        );
        assert!(ids.insert(b.id.clone()), "duplicate browser id: {b:?}");
    }
}
