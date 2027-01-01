//! Windows installation integration (dual-scope paths, elevation, shortcuts, registry,
//! service inspection/replacement, self-delete).

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::slice;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_RoamingAppData,
    FOLDERID_System,
};

use crate::payload::{STAGED_INDEXD_FILENAME, read_installed_manifest};

pub const APP_DISPLAY_NAME: &str = "Nianova";
pub const APP_PUBLISHER: &str = "nookloom";
pub const APP_EXE_NAME: &str = "nianova-app.exe";
pub const INDEXD_EXE_NAME: &str = "nianova-indexd.exe";
pub const UNINSTALL_EXE_NAME: &str = "uninstall.exe";
pub const SHORTCUT_NAME: &str = "Nianova.lnk";
pub const SERVICE_NAME: &str = "NianovaIndexd";
pub const AUTOLAUNCH_VALUE_NAME: &str = "Nianova";

const UNINSTALL_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Nianova";
const RUN_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallScope {
    User,
    System,
}

impl InstallScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Self::User),
            "system" | "machine" | "all-users" => Some(Self::System),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingInstall {
    pub version: String,
    pub install_dir: PathBuf,
    pub scope: InstallScope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingServiceInfo {
    pub exe_path: Option<PathBuf>,
    pub is_running: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceOpOutcome {
    Installed,
    Uninstalled,
    NotInstalled,
    Cancelled,
    Failed(String),
}

pub fn recommended_scope() -> InstallScope {
    if is_elevated() {
        InstallScope::System
    } else {
        InstallScope::User
    }
}

pub fn default_install_dir_for_scope(scope: InstallScope) -> Option<PathBuf> {
    match scope {
        InstallScope::User => local_app_data_dir().map(|d| d.join("Programs").join("nianova")),
        InstallScope::System => {
            let base = std::env::var_os("ProgramFiles")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
            Some(base.join("nianova"))
        }
    }
}

pub fn default_data_dir() -> Option<PathBuf> {
    local_app_data_dir().map(|d| d.join("nookloom").join("nianova"))
}

fn known_folder_path(folder: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

    let mut path_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: requesting a shell known folder path; non-null result is freed via CoTaskMemFree.
    let hr = unsafe { SHGetKnownFolderPath(folder, 0, ptr::null_mut(), &mut path_ptr) };
    if path_ptr.is_null() {
        return None;
    }
    let result = if hr == 0 {
        // SAFETY: on S_OK SHGetKnownFolderPath guarantees a NUL-terminated UTF-16 buffer.
        unsafe {
            let mut len = 0usize;
            while *path_ptr.add(len) != 0 {
                len += 1;
            }
            let wide = slice::from_raw_parts(path_ptr, len);
            Some(PathBuf::from(OsString::from_wide(wide)))
        }
    } else {
        None
    };
    // SAFETY: pointer was allocated by SHGetKnownFolderPath via CoTaskMemAlloc.
    unsafe {
        CoTaskMemFree(path_ptr.cast());
    }
    result
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn local_app_data_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_LocalAppData).or_else(|| env_dir("LOCALAPPDATA"))
}

fn roaming_app_data_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_RoamingAppData).or_else(|| env_dir("APPDATA"))
}

fn user_desktop_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_Desktop)
        .or_else(|| env_dir("USERPROFILE").map(|profile| profile.join("Desktop")))
}

/// Best-effort append-only diagnostic log written to
/// `%LOCALAPPDATA%\nookloom\nianova\logs\nianova-installer.log`.
/// Any directory or file error is silently ignored so it can never block an install.
pub fn append_installer_log(message: &str) {
    let Some(log_dir) = default_data_dir().map(|d| d.join("logs")) else {
        return;
    };
    if fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    let path = log_dir.join("nianova-installer.log");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write as _;
        let line = format!("[{}] {message}\n", installer_log_timestamp());
        let _ = file.write_all(line.as_bytes());
    }
}

fn installer_log_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = now.as_secs();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    // Civil date from days since 1970-01-01 (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;
    let millis = now.subsec_millis();
    format!("{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}.{millis:03}Z")
}

/// Validates an installation directory before writing files or registering uninstall entries.
///
/// Rejects empty, relative, UNC/device, traversal (`..`), drive root, and exact OS system
/// or user-profile root directories.
pub fn validate_install_dir(path: &Path) -> Result<PathBuf> {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("安装目录不能为空");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("安装目录包含非法控制字符");
    }
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        bail!("安装目录不支持网络 UNC 或设备路径");
    }

    let candidate = Path::new(trimmed);
    if !candidate.is_absolute() {
        bail!("安装目录必须是绝对路径");
    }
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!("安装目录不能包含 '..' 上级目录跳转");
    }

    let norm = normalize_for_compare(candidate);
    if is_drive_or_fs_root(&norm) {
        bail!("不能直接安装到磁盘根目录");
    }

    let mut forbidden_roots: Vec<String> = vec![
        r"c:\windows",
        r"c:\program files",
        r"c:\program files (x86)",
        r"c:\programdata",
        r"c:\users",
        r"c:\system volume information",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    for env_key in [
        "WINDIR",
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Ok(val) = std::env::var(env_key)
            && !val.trim().is_empty()
        {
            forbidden_roots.push(normalize_for_compare(Path::new(val.trim())));
        }
    }

    if forbidden_roots.iter().any(|r| r == &norm) {
        bail!("不能直接安装到系统或用户根目录，请指定子目录（例如 …\\Programs\\nianova）");
    }

    let cleaned = trimmed.trim_end_matches(['\\', '/']);
    Ok(PathBuf::from(cleaned))
}

fn normalize_for_compare(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\")
        .unwrap_or(&raw)
        .replace('/', "\\")
        .to_lowercase();
    stripped.trim_end_matches('\\').to_owned()
}

fn is_drive_or_fs_root(norm_lower: &str) -> bool {
    if norm_lower.is_empty() {
        return true;
    }
    let bytes = norm_lower.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_same_or_descendant(norm_candidate: &str, norm_root: &str) -> bool {
    if norm_root.is_empty() {
        return false;
    }
    if norm_candidate == norm_root {
        return true;
    }
    let Some(rest) = norm_candidate.strip_prefix(norm_root) else {
        return false;
    };
    rest.starts_with('\\')
}

/// Returns `true` iff `a` and `b` denote the same path after stripping verbatim prefixes,
/// normalizing separators, and ASCII-lowercasing.
pub fn paths_equal_case_insensitive(a: &Path, b: &Path) -> bool {
    normalize_for_compare(a) == normalize_for_compare(b)
}

/// Returns `true` iff `candidate` equals `dir` or is located underneath `dir`.
pub fn path_is_inside_dir(candidate: &Path, dir: &Path) -> bool {
    is_same_or_descendant(
        &normalize_for_compare(candidate),
        &normalize_for_compare(dir),
    )
}

/// Returns `true` when `path` lies inside `%ProgramFiles%`, `%ProgramFiles(x86)%`, or
/// `%ProgramData%` (including standard `C:\` fallbacks).
pub fn is_protected_system_path(path: &Path) -> bool {
    let norm = normalize_for_compare(path);
    let mut protected_roots: Vec<String> = vec![
        r"c:\program files".to_owned(),
        r"c:\program files (x86)".to_owned(),
        r"c:\programdata".to_owned(),
    ];
    for env_key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramData"] {
        if let Ok(val) = std::env::var(env_key)
            && !val.trim().is_empty()
        {
            protected_roots.push(normalize_for_compare(Path::new(val.trim())));
        }
    }
    protected_roots
        .iter()
        .any(|root| is_same_or_descendant(&norm, root))
}

/// Returns `true` when the current process is not elevated and `path` either lies in a
/// protected system directory or fails a temporary write probe at the nearest existing ancestor.
pub fn requires_elevation_for_dir(path: &Path) -> bool {
    if is_elevated() {
        return false;
    }
    if is_protected_system_path(path) {
        return true;
    }
    let mut probe_dir = Some(path);
    while let Some(dir) = probe_dir {
        if dir.exists() {
            if !dir.is_dir() {
                return true;
            }
            return tempfile::Builder::new()
                .prefix(".nianova-probe-")
                .tempfile_in(dir)
                .is_err();
        }
        probe_dir = dir.parent();
    }
    true
}

/// Strictly verifies that a candidate data-purge path is absolute, non-UNC, free of `..`,
/// and ends with exactly `nookloom\nianova`.
pub fn is_safe_purge_data_dir(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
        || !path.is_absolute()
    {
        return false;
    }
    let mut normals = Vec::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => return false,
            Component::Normal(seg) => normals.push(seg.to_string_lossy().to_lowercase()),
            _ => {}
        }
    }
    if normals.len() < 2 {
        return false;
    }
    normals[normals.len() - 2] == "nookloom" && normals[normals.len() - 1] == "nianova"
}

/// Deletes the user data directory ONLY when [`is_safe_purge_data_dir`] passes.
#[allow(dead_code)] // Retained for callers and unit tests that do not need to preserve a file.
pub fn purge_user_data_dir(path: &Path) -> Result<bool> {
    purge_user_data_dir_preserving(path, None)
}

/// Windows `FILE_ATTRIBUTE_REPARSE_POINT` flag (junctions, symlinks, mount points).
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Validates the directory chain from its root before walking or deleting its contents.
fn plain_directory_exists(path: &Path) -> std::io::Result<bool> {
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.is_dir() && !is_reparse_or_symlink(&meta) => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "expected a directory without a reparse point: {}",
                        ancestor.display()
                    ),
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

#[allow(clippy::permissions_set_readonly_false)] // Windows-only read-only attribute clearing.
fn clear_readonly(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !is_reparse_or_symlink(&meta)
        && meta.permissions().readonly()
    {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

fn is_transient_remove_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5) | Some(32))
}

/// Retries transient Windows lock/access errors at most 10 times within a 1-second budget.
fn retry_transient_remove<T, F: FnMut() -> std::io::Result<T>>(mut op: F) -> std::io::Result<T> {
    const MAX_ATTEMPTS: usize = 10;
    let deadline = std::time::Instant::now() + Duration::from_millis(1000);
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(err) => {
                attempt += 1;
                if attempt >= MAX_ATTEMPTS || !is_transient_remove_error(&err) {
                    return Err(err);
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(err);
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(60)));
            }
        }
    }
}

/// Deletes a single file, symlink/junction, or directory tree without following reparse points,
/// clearing read-only attributes and retrying transient locks.
fn remove_path_robust(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !is_reparse_or_symlink(&meta) {
        for entry in fs::read_dir(path)? {
            remove_path_robust(&entry?.path())?;
        }
        retry_transient_remove(|| {
            clear_readonly(path);
            fs::remove_dir(path)
        })
    } else {
        retry_transient_remove(|| {
            clear_readonly(path);
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) => match fs::remove_dir(path) {
                    Ok(()) => Ok(()),
                    Err(_) => Err(err),
                },
            }
        })
    }
}

/// Deletes every entry inside `dir` except `keep` itself and `keep`'s ancestor directories.
fn remove_dir_children_preserving(dir: &Path, keep: &Path) -> std::io::Result<bool> {
    let mut removed = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        // `path_is_inside_dir(keep, entry)` holds iff `entry` equals `keep` or is an ancestor
        // directory of `keep` (case-insensitive, separator-normalized).
        if path_is_inside_dir(keep, &entry_path) {
            let meta = fs::symlink_metadata(&entry_path)?;
            if meta.is_dir() && !is_reparse_or_symlink(&meta) {
                removed |= remove_dir_children_preserving(&entry_path, keep)?;
            }
        } else {
            remove_path_robust(&entry_path)?;
            removed = true;
        }
    }
    Ok(removed)
}

/// Deletes the user data directory ONLY when [`is_safe_purge_data_dir`] passes.
///
/// When `preserve_file` is inside `path` (for example the running installer located in
/// `cache\updates\`), every entry except `preserve_file` and its parent directory chain is
/// removed so the running process image stays readable and deletable later.
pub fn purge_user_data_dir_preserving(path: &Path, preserve_file: Option<&Path>) -> Result<bool> {
    if !is_safe_purge_data_dir(path) {
        bail!(
            "refusing to purge directory that does not end with nookloom\\nianova: {}",
            path.display()
        );
    }
    if !plain_directory_exists(path)
        .with_context(|| format!("failed to validate user data dir {}", path.display()))?
    {
        return Ok(false);
    }
    let preserve = preserve_file
        .filter(|keep| path_is_inside_dir(keep, path) && !paths_equal_case_insensitive(keep, path));
    match preserve {
        Some(keep) => remove_dir_children_preserving(path, keep),
        None => remove_path_robust(path).map(|()| true),
    }
    .with_context(|| format!("failed to purge user data dir {}", path.display()))
}

/// Schedules deletion of a temporary installer `.exe` inside `data_dir` (and its empty parent
/// folder via plain `rmdir`, never `rmdir /s`) after the installer process exits.
pub fn schedule_cleanup_temp_installer(exe_path: &Path, data_dir: &Path) -> Result<()> {
    if !is_safe_purge_data_dir(data_dir)
        || !path_is_inside_dir(exe_path, data_dir)
        || paths_equal_case_insensitive(exe_path, data_dir)
    {
        bail!(
            "refusing to schedule temp installer cleanup outside data dir: {}",
            exe_path.display()
        );
    }
    let Some(parent) = exe_path.parent() else {
        bail!(
            "temp installer path has no parent directory: {}",
            exe_path.display()
        );
    };
    if !path_is_inside_dir(parent, data_dir) {
        bail!(
            "refusing to schedule temp installer cleanup with parent outside data dir: {}",
            parent.display()
        );
    }
    if !is_safe_cmd_arg_path(exe_path)
        || !is_safe_cmd_arg_path(parent)
        || !is_safe_cmd_arg_path(data_dir)
    {
        bail!(
            "refusing to schedule temp installer cleanup for unsafe shell path: {}",
            exe_path.display()
        );
    }

    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let raw = format!(
        "/C ping 127.0.0.1 -n 3 >nul & del /f /q \"{}\" & rmdir \"{}\"",
        exe_path.display(),
        parent.display()
    );
    Command::new("cmd.exe")
        .raw_arg(raw)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to schedule temp installer cleanup")?;
    Ok(())
}

pub fn desktop_shortcut_path(scope: InstallScope) -> Option<PathBuf> {
    match scope {
        InstallScope::User => user_desktop_dir().map(|d| d.join(SHORTCUT_NAME)),
        InstallScope::System => {
            let public_root = std::env::var_os("PUBLIC")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"));
            Some(public_root.join("Desktop").join(SHORTCUT_NAME))
        }
    }
}

pub fn start_menu_shortcut_path(scope: InstallScope) -> Option<PathBuf> {
    match scope {
        InstallScope::User => roaming_app_data_dir().map(|d| {
            d.join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join(SHORTCUT_NAME)
        }),
        InstallScope::System => {
            let program_data = std::env::var_os("ProgramData")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
            Some(
                program_data
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs")
                    .join(SHORTCUT_NAME),
            )
        }
    }
}

pub fn remove_shortcuts(scope: InstallScope) {
    for path in [
        desktop_shortcut_path(scope),
        start_menu_shortcut_path(scope),
    ]
    .into_iter()
    .flatten()
    {
        if path.is_file() {
            let _ = fs::remove_file(&path);
        }
    }
}

pub fn is_safe_cmd_arg_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    !raw.is_empty()
        && !raw
            .chars()
            .any(|c| c.is_control() || matches!(c, '&' | '|' | '<' | '>' | '^' | '"' | '%'))
}

/// Quotes a single Windows command-line argument following `CommandLineToArgvW` rules.
pub fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'))
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Validates a Windows user SID string before forwarding it to `--allowed-sid`.
pub fn is_valid_sid_arg(sid: &str) -> bool {
    let s = sid.trim();
    if s.len() > 128 || !s.starts_with("S-1-") {
        return false;
    }
    let rest = &s[4..];
    !rest.is_empty()
        && rest
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// Extracts the executable path from `sc.exe qc` output's `BINARY_PATH_NAME` line.
pub fn parse_sc_qc_binary_path(output: &str) -> Option<PathBuf> {
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(pos) = trimmed.find("BINARY_PATH_NAME") else {
            continue;
        };
        if pos != 0 {
            continue;
        }
        let after = trimmed["BINARY_PATH_NAME".len()..].trim_start();
        let value = after.strip_prefix(':')?.trim();
        if value.is_empty() {
            return None;
        }
        if let Some(rest) = value.strip_prefix('"') {
            let end_quote = rest.find('"')?;
            let exe = &rest[..end_quote];
            return (!exe.trim().is_empty()).then(|| PathBuf::from(exe));
        }
        let exe_end = value
            .find(|c: char| c.is_whitespace())
            .unwrap_or(value.len());
        let exe = &value[..exe_end];
        return (!exe.is_empty()).then(|| PathBuf::from(exe));
    }
    None
}

/// Returns `true` when `sc.exe query` output reports `STATE` as `RUNNING`.
pub fn parse_sc_query_is_running(output: &str) -> bool {
    output.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("STATE") && trimmed.contains("RUNNING")
    })
}

/// Detects an installation directly inside `dir` by reading `installed-manifest.json`,
/// preserving the registry scope if `dir` matches an entry from [`detect_existing_installs`].
pub fn detect_install_in_dir(dir: &Path, fallback_scope: InstallScope) -> Option<ExistingInstall> {
    let manifest = read_installed_manifest(dir).ok().flatten()?;
    let version = manifest.version.trim().to_owned();
    if version.is_empty() {
        return None;
    }
    let scope = detect_existing_installs()
        .into_iter()
        .find(|item| paths_equal_case_insensitive(&item.install_dir, dir))
        .map_or(fallback_scope, |item| item.scope);
    Some(ExistingInstall {
        version,
        install_dir: dir.to_path_buf(),
        scope,
    })
}

mod platform {
    use super::*;
    use std::ffi::{OsString, c_void};
    use std::mem::size_of;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::ptr;
    use std::slice;
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SERVICE_DOES_NOT_EXIST,
        ERROR_SUCCESS, HANDLE, HWND, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
    };
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_DWORD,
        REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, GetCurrentProcess, GetExitCodeProcess,
        OpenProcessToken, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, LoadImageW,
        SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_HIDE, SW_SHOWNORMAL, SendMessageW,
        WM_SETICON,
    };
    use windows_sys::core::PWSTR;

    struct OwnedHandle(HANDLE);

    impl OwnedHandle {
        fn from_raw(raw: HANDLE) -> Option<Self> {
            if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(Self(raw))
            }
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: `OwnedHandle` exclusively owns a valid kernel handle.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    struct LocalFreeGuard(*mut c_void);

    impl Drop for LocalFreeGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: pointer was allocated by Windows APIs requiring `LocalFree`.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(Some(0))
            .collect()
    }

    fn scope_root_key(scope: InstallScope) -> HKEY {
        match scope {
            InstallScope::User => HKEY_CURRENT_USER,
            InstallScope::System => HKEY_LOCAL_MACHINE,
        }
    }

    pub fn is_elevated() -> bool {
        let mut raw_token: HANDLE = ptr::null_mut();
        // SAFETY: querying current process token with TOKEN_QUERY.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
        if ok == 0 {
            return false;
        }
        let Some(token) = OwnedHandle::from_raw(raw_token) else {
            return false;
        };
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len: u32 = 0;
        // SAFETY: `elevation` buffer matches `size_of::<TOKEN_ELEVATION>()`.
        let got = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
        };
        got != 0 && elevation.TokenIsElevated != 0
    }

    pub fn current_user_sid_string() -> Option<String> {
        let mut raw_token: HANDLE = ptr::null_mut();
        // SAFETY: querying current process token with TOKEN_QUERY.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
            return None;
        }
        let token = OwnedHandle::from_raw(raw_token)?;

        let mut needed: u32 = 0;
        // SAFETY: sizing call with null buffer returns required byte count.
        unsafe {
            let _ = GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return None;
        }

        let mut buf = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
        // SAFETY: `buf` is 8-byte aligned and at least `needed` bytes long.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return None;
        }

        // SAFETY: `GetTokenInformation(TokenUser)` initializes a `TOKEN_USER` at the start of `buf`.
        let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
        let mut sid_ptr: PWSTR = ptr::null_mut();
        // SAFETY: `token_user.User.Sid` points inside `buf` which stays alive for this call.
        if unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr) } == 0
            || sid_ptr.is_null()
        {
            return None;
        }
        let _guard = LocalFreeGuard(sid_ptr.cast::<c_void>());

        let mut len = 0usize;
        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
        unsafe {
            while *sid_ptr.add(len) != 0 {
                len += 1;
            }
            let wide = slice::from_raw_parts(sid_ptr, len);
            Some(OsString::from_wide(wide).to_string_lossy().into_owned())
        }
    }

    pub fn attach_parent_console_if_cli() {
        // SAFETY: Win32 AttachConsole accepts ATTACH_PARENT_PROCESS safely; failure simply
        // means there is no parent console or one is already attached.
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    pub fn set_window_icon_from_exe(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        // SAFETY: GetModuleHandleW(null) returns the current executable module handle.
        let hinst = unsafe { GetModuleHandleW(ptr::null()) };
        if hinst.is_null() {
            return;
        }
        // Resource ID 1 matches `1 ICON "..."` emitted by build.rs (equivalent to MAKEINTRESOURCEW(1)).
        let icon_id = ptr::without_provenance::<u16>(1);
        let target_hwnd = hwnd as HWND;
        // SAFETY: `target_hwnd` is a valid Win32 window handle provided by the caller; icons
        // loaded with `LR_SHARED` are system-managed and must not be freed via `DestroyIcon`.
        unsafe {
            let big_cx = GetSystemMetrics(SM_CXICON);
            let big_cy = GetSystemMetrics(SM_CYICON);
            let big_icon = LoadImageW(
                hinst,
                icon_id,
                IMAGE_ICON,
                big_cx,
                big_cy,
                LR_SHARED | LR_DEFAULTCOLOR,
            );
            if !big_icon.is_null() {
                SendMessageW(
                    target_hwnd,
                    WM_SETICON,
                    ICON_BIG as usize,
                    big_icon as isize,
                );
            }

            let small_cx = GetSystemMetrics(SM_CXSMICON);
            let small_cy = GetSystemMetrics(SM_CYSMICON);
            let small_icon = LoadImageW(
                hinst,
                icon_id,
                IMAGE_ICON,
                small_cx,
                small_cy,
                LR_SHARED | LR_DEFAULTCOLOR,
            );
            if !small_icon.is_null() {
                SendMessageW(
                    target_hwnd,
                    WM_SETICON,
                    ICON_SMALL as usize,
                    small_icon as isize,
                );
            }
        }
    }

    pub fn stop_running_app(exe_name: &str) {
        let _ = Command::new("taskkill.exe")
            .args(["/F", "/IM", exe_name])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        std::thread::sleep(Duration::from_millis(250));
    }

    pub fn create_shortcut(
        lnk_path: &Path,
        target: &Path,
        workdir: &Path,
        icon: &Path,
        description: &str,
    ) -> Result<()> {
        if let Some(parent) = lnk_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create shortcut parent dir {}", parent.display())
            })?;
        }
        let script = "$s=(New-Object -ComObject WScript.Shell).CreateShortcut($env:NL_LNK_PATH); \
                      $s.TargetPath=$env:NL_TARGET; \
                      $s.WorkingDirectory=$env:NL_WORKDIR; \
                      $s.IconLocation=$env:NL_ICON; \
                      $s.Description=$env:NL_DESC; \
                      $s.Save()";
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("NL_LNK_PATH", lnk_path)
            .env("NL_TARGET", target)
            .env("NL_WORKDIR", workdir)
            .env("NL_ICON", format!("{},0", icon.display()))
            .env("NL_DESC", description)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .status()
            .context("failed to launch powershell.exe to create shortcut")?;
        if !status.success() {
            bail!(
                "shortcut creation failed for {} (exit {:?})",
                lnk_path.display(),
                status.code()
            );
        }
        Ok(())
    }

    fn reg_set_sz(hkey: HKEY, name: &str, value: &str) -> Result<()> {
        let name_w = to_wide_null(name);
        let value_w = to_wide_null(value);
        let byte_len = (value_w.len() * size_of::<u16>()) as u32;
        // SAFETY: `hkey` is an open key, `name_w` and `value_w` are valid NUL-terminated UTF-16.
        let status = unsafe {
            RegSetValueExW(
                hkey,
                name_w.as_ptr(),
                0,
                REG_SZ,
                value_w.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegSetValueExW({name}) failed with Win32 error {status}");
        }
        Ok(())
    }

    fn reg_set_dword(hkey: HKEY, name: &str, value: u32) -> Result<()> {
        let name_w = to_wide_null(name);
        let bytes = value.to_le_bytes();
        // SAFETY: `hkey` is an open key and `bytes` is a valid 4-byte DWORD.
        let status = unsafe {
            RegSetValueExW(
                hkey,
                name_w.as_ptr(),
                0,
                REG_DWORD,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegSetValueExW({name}) DWORD failed with Win32 error {status}");
        }
        Ok(())
    }

    fn reg_query_sz(hkey: HKEY, name: &str) -> Option<String> {
        let name_w = to_wide_null(name);
        let mut value_type: u32 = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: sizing query with null output buffer.
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS || (value_type != REG_SZ && value_type != REG_EXPAND_SZ) {
            return None;
        }
        if byte_len == 0 {
            return Some(String::new());
        }
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(size_of::<u16>())];
        let mut actual_bytes = (buf.len() * size_of::<u16>()) as u32;
        // SAFETY: `buf` is allocated to at least `actual_bytes` bytes.
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let u16_len = (actual_bytes as usize) / size_of::<u16>();
        let slice = &buf[..u16_len.min(buf.len())];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(
            OsString::from_wide(&slice[..end])
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn detect_install_in_registry(scope: InstallScope) -> Option<ExistingInstall> {
        let subkey_w = to_wide_null(UNINSTALL_REG_SUBKEY);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: opening Uninstall subkey read-only.
        let status = unsafe {
            RegOpenKeyExW(
                scope_root_key(scope),
                subkey_w.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let install_loc = reg_query_sz(hkey, "InstallLocation");
        let display_ver = reg_query_sz(hkey, "DisplayVersion");
        // SAFETY: `hkey` was opened by RegOpenKeyExW above.
        unsafe {
            RegCloseKey(hkey);
        }

        let dir_str = install_loc?.trim().to_owned();
        if dir_str.is_empty() {
            return None;
        }
        let install_dir = PathBuf::from(dir_str);
        if !install_dir.is_dir() {
            return None;
        }
        let version = display_ver
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                read_installed_manifest(&install_dir)
                    .ok()
                    .flatten()
                    .map(|m| m.version)
            })
            .unwrap_or_default();
        if version.is_empty() {
            return None;
        }
        Some(ExistingInstall {
            version,
            install_dir,
            scope,
        })
    }

    pub fn detect_existing_installs() -> Vec<ExistingInstall> {
        let mut found = Vec::new();
        for scope in [InstallScope::System, InstallScope::User] {
            if let Some(entry) = detect_install_in_registry(scope) {
                found.push(entry);
            }
        }
        found
    }

    pub fn write_uninstall_registry(
        install_dir: &Path,
        version: &str,
        estimated_size_kib: u32,
        scope: InstallScope,
    ) -> Result<()> {
        let subkey_w = to_wide_null(UNINSTALL_REG_SUBKEY);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: creating/opening Uninstall subkey in HKCU or HKLM with KEY_SET_VALUE.
        let status = unsafe {
            RegCreateKeyExW(
                scope_root_key(scope),
                subkey_w.as_ptr(),
                0,
                ptr::null_mut(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!(
                "RegCreateKeyExW({UNINSTALL_REG_SUBKEY}, scope={}) failed with Win32 error {status}",
                scope.as_str()
            );
        }

        let res = (|| {
            let install_str = install_dir.to_string_lossy();
            let display_icon = format!("{},0", install_dir.join(APP_EXE_NAME).display());
            let uninstall_cmd = format!(
                "\"{}\" --uninstall",
                install_dir.join(UNINSTALL_EXE_NAME).display()
            );
            reg_set_sz(hkey, "DisplayName", APP_DISPLAY_NAME)?;
            reg_set_sz(hkey, "DisplayVersion", version)?;
            reg_set_sz(hkey, "Publisher", APP_PUBLISHER)?;
            reg_set_sz(hkey, "InstallLocation", &install_str)?;
            reg_set_sz(hkey, "DisplayIcon", &display_icon)?;
            reg_set_sz(hkey, "UninstallString", &uninstall_cmd)?;
            reg_set_dword(hkey, "NoModify", 1)?;
            reg_set_dword(hkey, "NoRepair", 1)?;
            reg_set_dword(hkey, "EstimatedSize", estimated_size_kib)?;
            Ok(())
        })();

        // SAFETY: `hkey` was opened by RegCreateKeyExW above.
        unsafe {
            RegCloseKey(hkey);
        }
        res
    }

    pub fn remove_uninstall_registry(scope: InstallScope) -> Result<()> {
        let subkey_w = to_wide_null(UNINSTALL_REG_SUBKEY);
        // SAFETY: deleting Uninstall subkey in HKCU or HKLM if present.
        let status = unsafe { RegDeleteKeyW(scope_root_key(scope), subkey_w.as_ptr()) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            bail!(
                "RegDeleteKeyW({UNINSTALL_REG_SUBKEY}, scope={}) failed with Win32 error {status}",
                scope.as_str()
            );
        }
        let _ = remove_autolaunch_value();
        Ok(())
    }

    fn remove_autolaunch_value() -> Result<()> {
        let subkey_w = to_wide_null(RUN_REG_SUBKEY);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: opening HKCU Run key for deleting value; ignore if key missing.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            bail!("RegOpenKeyExW({RUN_REG_SUBKEY}) failed with Win32 error {status}");
        }
        let name_w = to_wide_null(AUTOLAUNCH_VALUE_NAME);
        // SAFETY: deleting named value if present.
        let del_status = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
        unsafe {
            RegCloseKey(hkey);
        }
        if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
            bail!("RegDeleteValueW({AUTOLAUNCH_VALUE_NAME}) failed with Win32 error {del_status}");
        }
        Ok(())
    }

    pub fn set_autolaunch(install_dir: &Path, enabled: bool) -> Result<()> {
        if !enabled {
            return remove_autolaunch_value();
        }
        let subkey_w = to_wide_null(RUN_REG_SUBKEY);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: creating/opening HKCU Run key.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                ptr::null_mut(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            bail!("RegCreateKeyExW({RUN_REG_SUBKEY}) failed with Win32 error {status}");
        }
        let cmd = format!("\"{}\"", install_dir.join(APP_EXE_NAME).display());
        let res = reg_set_sz(hkey, AUTOLAUNCH_VALUE_NAME, &cmd);
        // SAFETY: closing opened registry handle.
        unsafe {
            RegCloseKey(hkey);
        }
        res
    }

    pub fn relaunch_elevated(exe: &Path, args: &[String]) -> Result<bool> {
        let params = args
            .iter()
            .map(|a| quote_win_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        let verb_w = to_wide_null("runas");
        let file_w = to_wide_null(&exe.to_string_lossy());
        let params_w = to_wide_null(&params);
        let dir_w = exe.parent().map(|p| to_wide_null(&p.to_string_lossy()));

        // SAFETY: SHELLEXECUTEINFOW is zero-initializable; all pointer buffers stay alive
        // throughout ShellExecuteExW.
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.lpVerb = verb_w.as_ptr();
        info.lpFile = file_w.as_ptr();
        info.lpParameters = params_w.as_ptr();
        info.lpDirectory = dir_w.as_ref().map_or(ptr::null(), Vec::as_ptr);
        info.nShow = SW_SHOWNORMAL;

        let ok = unsafe { ShellExecuteExW(&mut info) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                return Ok(false);
            }
            return Err(err).context("failed to relaunch installer with administrator privileges");
        }
        Ok(true)
    }

    pub fn query_indexd_service() -> Option<ExistingServiceInfo> {
        let qc_out = Command::new("sc.exe")
            .args(["qc", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !qc_out.status.success() {
            return None;
        }
        let qc_text = String::from_utf8_lossy(&qc_out.stdout);
        let exe_path = parse_sc_qc_binary_path(&qc_text);

        let query_out = Command::new("sc.exe")
            .args(["query", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok();
        let is_running = query_out
            .filter(|o| o.status.success())
            .is_some_and(|o| parse_sc_query_is_running(&String::from_utf8_lossy(&o.stdout)));

        Some(ExistingServiceInfo {
            exe_path,
            is_running,
        })
    }

    pub fn is_indexd_service_installed() -> bool {
        query_indexd_service().is_some()
    }

    fn indexd_service_is_stopped_or_absent() -> bool {
        let Some(system_dir) = known_folder_path(&FOLDERID_System) else {
            return false;
        };
        let Ok(output) = Command::new(system_dir.join("sc.exe"))
            .args(["query", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return output.status.code() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32);
        }
        // SERVICE_STOPPED is state 1. Pending and paused states may still hold the cache.
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once(':'))
            .any(|(field, value)| {
                field.trim() == "STATE" && value.split_whitespace().next() == Some("1")
            })
    }

    fn open_cache_parents(path: &Path) -> std::io::Result<Vec<fs::File>> {
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let parents: Vec<_> = path.ancestors().skip(1).collect();
        parents
            .into_iter()
            .rev()
            .map(|parent| {
                let handle = fs::OpenOptions::new()
                    .access_mode(FILE_READ_ATTRIBUTES)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(parent)?;
                let meta = handle.metadata()?;
                if !meta.is_dir() || is_reparse_or_symlink(&meta) {
                    return Err(std::io::ErrorKind::InvalidInput.into());
                }
                Ok(handle)
            })
            .collect()
    }

    #[cfg(test)]
    mod machine_cache_tests {
        use super::open_cache_parents;
        use std::{fs, process::Command};

        #[test]
        fn cache_parent_validation_rejects_junctions() {
            let temp = tempfile::TempDir::new().unwrap();
            let data = temp.path().join("nookloom").join("nianova");
            let outside = temp.path().join("outside");
            fs::create_dir_all(&data).unwrap();
            fs::create_dir_all(outside.join("index-mmap")).unwrap();
            let sentinel = outside.join("index-mmap").join("sentinel");
            fs::write(&sentinel, b"untouched").unwrap();
            let cache = data.join("cache");
            fs::create_dir(&cache).unwrap();
            assert!(open_cache_parents(&cache.join("index-mmap")).is_ok());
            fs::remove_dir(&cache).unwrap();
            let result = Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&cache)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            assert!(open_cache_parents(&cache.join("index-mmap")).is_err());
            assert_eq!(fs::read(sentinel).unwrap(), b"untouched");
        }
    }

    /// Clears only the machine mmap cache, after confirming the index service is offline.
    pub fn best_effort_purge_machine_mmap_cache() {
        let Some(data_dir) = known_folder_path(&FOLDERID_ProgramData)
            .map(|base| base.join("nookloom").join("nianova"))
            .filter(|dir| is_safe_purge_data_dir(dir))
        else {
            return;
        };
        let cache_dir = data_dir.join("cache").join("index-mmap");
        let Ok(exe_path) = std::env::current_exe() else {
            return;
        };
        if path_is_inside_dir(&exe_path, &cache_dir) || !indexd_service_is_stopped_or_absent() {
            return;
        }
        // Keep the verified parents open without write/delete sharing during the removal.
        let Ok(_parents) = open_cache_parents(&cache_dir) else {
            return;
        };
        let Ok(meta) = fs::symlink_metadata(&cache_dir) else {
            return;
        };
        if !meta.is_dir() || is_reparse_or_symlink(&meta) {
            return;
        }
        // The Windows standard library removes directory trees without following symlinks.
        let _ = fs::remove_dir_all(cache_dir);
    }

    pub fn stop_indexd_service_and_wait(timeout: Duration) -> Result<()> {
        let Some(info) = query_indexd_service() else {
            return Ok(());
        };
        if !info.is_running {
            return Ok(());
        }
        let _ = Command::new("sc.exe")
            .args(["stop", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match query_indexd_service() {
                Some(s) if !s.is_running => return Ok(()),
                None => return Ok(()),
                Some(_) => std::thread::sleep(Duration::from_millis(150)),
            }
        }
        bail!("停止现有索引服务 {SERVICE_NAME} 超时")
    }

    pub fn delete_indexd_service_and_wait(timeout: Duration) -> Result<()> {
        if query_indexd_service().is_none() {
            return Ok(());
        }
        let output = Command::new("sc.exe")
            .args(["delete", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .context("failed to run sc.exe delete")?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let msg = if detail.trim().is_empty() {
                stdout.trim()
            } else {
                detail.trim()
            };
            bail!("删除旧索引服务失败：{msg}");
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if query_indexd_service().is_none() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        bail!("等待旧索引服务删除超时（可能被系统服务管理器窗口占用）")
    }

    fn run_indexd_direct(exe: &Path, args: &[String]) -> ServiceOpOutcome {
        if !exe.is_file() {
            return ServiceOpOutcome::Failed(format!("未找到索引服务程序：{}", exe.display()));
        }
        let output = match Command::new(exe)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(o) => o,
            Err(err) => return ServiceOpOutcome::Failed(format!("启动索引服务程序失败：{err}")),
        };
        if output.status.success() {
            ServiceOpOutcome::Installed
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let msg = stderr.trim();
            if msg.is_empty() {
                ServiceOpOutcome::Failed(format!("索引服务退出码：{:?}", output.status.code()))
            } else {
                ServiceOpOutcome::Failed(msg.to_owned())
            }
        }
    }

    fn run_elevated_and_wait(exe: &Path, args: &[String], installing: bool) -> ServiceOpOutcome {
        if !exe.is_file() {
            return ServiceOpOutcome::Failed(format!("未找到索引服务程序：{}", exe.display()));
        }
        let params = args
            .iter()
            .map(|a| quote_win_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        let verb_w = to_wide_null("runas");
        let file_w = to_wide_null(&exe.to_string_lossy());
        let params_w = to_wide_null(&params);
        let dir_w = exe.parent().map(|p| to_wide_null(&p.to_string_lossy()));

        // SAFETY: SHELLEXECUTEINFOW is plain zero-initializable FFI struct; all pointers
        // remain alive throughout ShellExecuteExW.
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb_w.as_ptr();
        info.lpFile = file_w.as_ptr();
        info.lpParameters = params_w.as_ptr();
        info.lpDirectory = dir_w.as_ref().map_or(ptr::null(), Vec::as_ptr);
        info.nShow = SW_HIDE;

        let ok = unsafe { ShellExecuteExW(&mut info) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                return ServiceOpOutcome::Cancelled;
            }
            return ServiceOpOutcome::Failed(format!("提权启动失败：{err}"));
        }
        if info.hProcess.is_null() {
            return ServiceOpOutcome::Failed("无法获取提权进程句柄".into());
        }

        // SAFETY: valid process handle returned by ShellExecuteExW with SEE_MASK_NOCLOSEPROCESS.
        unsafe {
            let wait_res = WaitForSingleObject(info.hProcess, 60_000);
            let mut exit_code: u32 = 1;
            let got_code = if wait_res == 0 {
                GetExitCodeProcess(info.hProcess, &mut exit_code) != 0
            } else {
                false
            };
            CloseHandle(info.hProcess);
            if wait_res != 0 {
                return ServiceOpOutcome::Failed("等待索引服务操作超时".into());
            }
            if !got_code {
                return ServiceOpOutcome::Failed("无法读取索引服务操作退出码".into());
            }
            if exit_code == 0 {
                if installing {
                    ServiceOpOutcome::Installed
                } else {
                    ServiceOpOutcome::Uninstalled
                }
            } else {
                ServiceOpOutcome::Failed(format!("索引服务退出码：{exit_code}"))
            }
        }
    }

    /// Elevated single-step helper used by `--replace-service`: stops the running service,
    /// promotes `nianova-indexd.exe.new` if present, removes the previous service registration
    /// (since `nianova-indexd.exe` only supports `--install`/`--uninstall`), registers the new
    /// service, and starts it.
    pub fn replace_staged_indexd_and_reinstall(
        install_dir: &Path,
        allowed_sid: Option<&str>,
    ) -> Result<ServiceOpOutcome> {
        let valid_dir = validate_install_dir(install_dir)?;
        if let Some(sid) = allowed_sid
            && !is_valid_sid_arg(sid)
        {
            bail!("invalid --allowed-sid value: {sid:?}");
        }

        if query_indexd_service().is_some() {
            stop_indexd_service_and_wait(Duration::from_secs(5))?;
        }

        let staged = valid_dir.join(STAGED_INDEXD_FILENAME);
        let target = valid_dir.join(INDEXD_EXE_NAME);
        if staged.is_file() {
            let mut last_err = None;
            let mut replaced = false;
            for _ in 0..15 {
                match fs::rename(&staged, &target) {
                    Ok(()) => {
                        replaced = true;
                        break;
                    }
                    Err(err) => {
                        last_err = Some(err);
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            if !replaced {
                let err = last_err.expect("at least one attempt recorded");
                return Err(err).with_context(|| {
                    format!(
                        "无法替换正在使用的索引服务程序 {} -> {}",
                        staged.display(),
                        target.display()
                    )
                });
            }
        }

        if !target.is_file() {
            return Ok(ServiceOpOutcome::Failed(format!(
                "未找到索引服务程序：{}",
                target.display()
            )));
        }

        let mode_flag = if query_indexd_service().is_some() {
            "--reinstall"
        } else {
            "--install"
        };
        let mut install_args = vec![mode_flag.to_owned()];
        if let Some(sid) = allowed_sid {
            install_args.push("--allowed-sid".to_owned());
            install_args.push(sid.trim().to_owned());
        }
        Ok(run_indexd_direct(&target, &install_args))
    }

    /// Installs or replaces `NianovaIndexd` in at most a single UAC prompt.
    pub fn install_or_replace_indexd_service(
        install_dir: &Path,
        replace_existing: bool,
        allowed_sid: Option<&str>,
    ) -> ServiceOpOutcome {
        if let Some(sid) = allowed_sid
            && !is_valid_sid_arg(sid)
        {
            return ServiceOpOutcome::Failed(format!("无效的用户 SID：{sid}"));
        }

        if is_elevated() {
            return match replace_staged_indexd_and_reinstall(install_dir, allowed_sid) {
                Ok(outcome) => outcome,
                Err(err) => ServiceOpOutcome::Failed(format!("{err:#}")),
            };
        }

        let helper_exe = {
            let uninstall = install_dir.join(UNINSTALL_EXE_NAME);
            if uninstall.is_file() {
                Some(uninstall)
            } else {
                std::env::current_exe().ok().filter(|p| p.is_file())
            }
        };

        if let Some(helper) = helper_exe {
            let mut args = vec![
                "--replace-service".to_owned(),
                "--install-dir".to_owned(),
                install_dir.to_string_lossy().into_owned(),
            ];
            if let Some(sid) = allowed_sid {
                args.push("--allowed-sid".to_owned());
                args.push(sid.trim().to_owned());
            }
            return run_elevated_and_wait(&helper, &args, true);
        }

        if replace_existing {
            return ServiceOpOutcome::Failed("未找到用于替换索引服务的辅助程序".into());
        }

        let exe = install_dir.join(INDEXD_EXE_NAME);
        let mut args = vec!["--install".to_owned()];
        if let Some(sid) = allowed_sid {
            args.push("--allowed-sid".to_owned());
            args.push(sid.trim().to_owned());
        }
        run_elevated_and_wait(&exe, &args, true)
    }

    pub fn uninstall_indexd_service(install_dir: &Path) -> ServiceOpOutcome {
        if !is_indexd_service_installed() {
            return ServiceOpOutcome::NotInstalled;
        }
        let exe = install_dir.join(INDEXD_EXE_NAME);
        if is_elevated() {
            if exe.is_file() {
                let output = Command::new(&exe)
                    .arg("--uninstall")
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output();
                if let Ok(o) = output
                    && o.status.success()
                {
                    return ServiceOpOutcome::Uninstalled;
                }
            }
            return match stop_indexd_service_and_wait(Duration::from_secs(5))
                .and_then(|()| delete_indexd_service_and_wait(Duration::from_secs(5)))
            {
                Ok(()) => ServiceOpOutcome::Uninstalled,
                Err(err) => ServiceOpOutcome::Failed(format!("{err:#}")),
            };
        }
        run_elevated_and_wait(&exe, &["--uninstall".to_owned()], false)
    }

    #[allow(dead_code)]
    pub fn launch_app(exe_path: &Path) -> Result<()> {
        let mut cmd = Command::new(exe_path);
        if let Some(parent) = exe_path.parent() {
            cmd.current_dir(parent);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to launch {}", exe_path.display()))?;
        Ok(())
    }

    pub fn wait_for_pid_exit(pid: u32, timeout: Duration) -> Result<bool> {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

        if pid == 0 {
            return Ok(true);
        }
        // SAFETY: waiting for an exiting process handle opened with SYNCHRONIZE.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if raw.is_null() {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return Ok(true);
            }
            return Err(err).with_context(|| format!("failed to open process {pid} to wait"));
        }
        let handle = OwnedHandle(raw);
        let timeout_ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
        let res = unsafe { WaitForSingleObject(handle.0, timeout_ms) };
        match res {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            other => bail!("WaitForSingleObject({pid}) failed with code {other}"),
        }
    }

    fn is_transient_launch_error(err: &std::io::Error) -> bool {
        matches!(err.raw_os_error(), Some(5) | Some(32))
    }

    /// Spawns via `build(flags)` trying breakaway-from-job flags first and falling back to
    /// `CREATE_NEW_PROCESS_GROUP`, retrying transient lock errors (5/32) for up to ~1.5s.
    fn spawn_with_job_breakaway_retry<F>(label: &Path, mut build: F) -> Result<()>
    where
        F: FnMut(u32) -> Command,
    {
        const FLAGS_OPTIONS: [u32; 2] = [
            CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
            CREATE_NEW_PROCESS_GROUP,
        ];
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut backoff = Duration::from_millis(50);
        loop {
            let mut last_err = None;
            for flags in FLAGS_OPTIONS {
                match build(flags).spawn() {
                    Ok(_child) => return Ok(()),
                    Err(err) => last_err = Some(err),
                }
            }
            let Some(err) = last_err else {
                bail!("no spawn flags configured");
            };
            if !is_transient_launch_error(&err) || Instant::now() >= deadline {
                return Err(err).with_context(|| format!("failed to launch {}", label.display()));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(backoff.min(remaining));
            backoff = (backoff * 2).min(Duration::from_millis(300));
        }
    }

    fn launch_via_explorer(exe_path: &Path, args: &[String]) -> Result<()> {
        let windir = std::env::var_os("WINDIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let candidate = windir.join("explorer.exe");
        let explorer = if candidate.is_file() {
            candidate
        } else {
            PathBuf::from("explorer.exe")
        };
        spawn_with_job_breakaway_retry(exe_path, |flags| {
            let mut cmd = Command::new(&explorer);
            cmd.arg(exe_path).args(args);
            if let Some(parent) = exe_path.parent() {
                cmd.current_dir(parent);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(flags);
            cmd
        })
    }

    /// Launches `exe_path` with `args`. When the installer is elevated, drops privileges by
    /// duplicating Explorer's desktop shell token so `nianova-app.exe` stays standard-user,
    /// falling back to launching through Explorer's desktop shell when token launch fails.
    pub fn launch_app_de_elevated(exe_path: &Path, args: &[String]) -> Result<()> {
        if !is_elevated() {
            return spawn_with_job_breakaway_retry(exe_path, |flags| {
                let mut cmd = Command::new(exe_path);
                cmd.args(args);
                if let Some(parent) = exe_path.parent() {
                    cmd.current_dir(parent);
                }
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(flags);
                cmd
            });
        }

        let token_channel = (|| -> Result<()> {
            use windows_sys::Win32::Security::{
                DuplicateTokenEx, SecurityImpersonation, TOKEN_ADJUST_DEFAULT,
                TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TokenPrimary,
            };
            use windows_sys::Win32::System::Threading::{
                CreateProcessWithTokenW, LOGON_WITH_PROFILE, OpenProcess, PROCESS_INFORMATION,
                PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
            };
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetShellWindow, GetWindowThreadProcessId,
            };

            // SAFETY: Querying desktop shell window owned by Explorer.
            let shell_hwnd = unsafe { GetShellWindow() };
            if shell_hwnd.is_null() {
                bail!("未找到桌面 Shell 窗口");
            }
            let mut shell_pid: u32 = 0;
            unsafe {
                let _ = GetWindowThreadProcessId(shell_hwnd, &mut shell_pid);
            }
            if shell_pid == 0 {
                bail!("无法获取 Explorer 进程 ID");
            }

            let shell_proc_raw =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, shell_pid) };
            let shell_proc = OwnedHandle::from_raw(shell_proc_raw)
                .ok_or_else(|| anyhow::anyhow!("无法打开 Explorer 进程句柄"))?;

            let mut shell_tok_raw: HANDLE = ptr::null_mut();
            if unsafe {
                OpenProcessToken(
                    shell_proc.0,
                    TOKEN_DUPLICATE | TOKEN_QUERY,
                    &mut shell_tok_raw,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error())
                    .context("OpenProcessToken(Explorer) failed");
            }
            let shell_tok = OwnedHandle::from_raw(shell_tok_raw)
                .ok_or_else(|| anyhow::anyhow!("Explorer token handle was null"))?;

            let mut primary_tok_raw: HANDLE = ptr::null_mut();
            let dup_ok = unsafe {
                DuplicateTokenEx(
                    shell_tok.0,
                    TOKEN_ASSIGN_PRIMARY
                        | TOKEN_DUPLICATE
                        | TOKEN_QUERY
                        | TOKEN_ADJUST_DEFAULT
                        | TOKEN_ADJUST_SESSIONID,
                    ptr::null(),
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut primary_tok_raw,
                )
            };
            if dup_ok == 0 {
                return Err(std::io::Error::last_os_error()).context("DuplicateTokenEx failed");
            }
            let primary_tok = OwnedHandle::from_raw(primary_tok_raw)
                .ok_or_else(|| anyhow::anyhow!("duplicated primary token handle was null"))?;

            let mut cmdline = quote_win_arg(&exe_path.to_string_lossy());
            for arg in args {
                cmdline.push(' ');
                cmdline.push_str(&quote_win_arg(arg));
            }
            let mut cmdline_w = to_wide_null(&cmdline);
            let app_w = to_wide_null(&exe_path.to_string_lossy());
            let dir_w = exe_path
                .parent()
                .map(|p| to_wide_null(&p.to_string_lossy()));
            let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
            startup.cb = size_of::<STARTUPINFOW>() as u32;

            let creation_flags_options = [
                CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
                CREATE_NEW_PROCESS_GROUP,
            ];
            let logon_flags_options = [0u32, LOGON_WITH_PROFILE];
            let mut last_err = None;

            for logon_flags in logon_flags_options {
                for creation_flags in creation_flags_options {
                    let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
                    let ok = unsafe {
                        CreateProcessWithTokenW(
                            primary_tok.0,
                            logon_flags,
                            app_w.as_ptr(),
                            cmdline_w.as_mut_ptr(),
                            creation_flags,
                            ptr::null(),
                            dir_w.as_ref().map_or(ptr::null(), Vec::as_ptr),
                            &startup,
                            &mut proc_info,
                        )
                    };
                    if ok != 0 {
                        if !proc_info.hThread.is_null() {
                            unsafe { CloseHandle(proc_info.hThread) };
                        }
                        if !proc_info.hProcess.is_null() {
                            unsafe { CloseHandle(proc_info.hProcess) };
                        }
                        return Ok(());
                    }
                    last_err = Some(std::io::Error::last_os_error());
                }
            }

            match last_err {
                Some(err) => Err(err).context("CreateProcessWithTokenW failed"),
                None => bail!("CreateProcessWithTokenW did not run"),
            }
        })();

        match token_channel {
            Ok(()) => Ok(()),
            Err(token_err) => {
                append_installer_log(&format!(
                    "launch_app_de_elevated token channel failed ({token_err:#}); falling back to explorer.exe for {}",
                    exe_path.display()
                ));
                eprintln!(
                    "de-elevated token launch failed ({token_err:#}); falling back to explorer.exe"
                );
                launch_via_explorer(exe_path, args).with_context(|| {
                    format!(
                        "de-elevated launch failed (token: {token_err:#}); explorer fallback for {} failed",
                        exe_path.display()
                    )
                })
            }
        }
    }

    pub fn schedule_self_delete(uninstall_exe: &Path, install_dir: &Path) -> Result<()> {
        if !is_safe_cmd_arg_path(uninstall_exe) || !is_safe_cmd_arg_path(install_dir) {
            bail!(
                "refusing to schedule self-delete for path with unsafe shell characters: {}",
                uninstall_exe.display()
            );
        }
        let raw = format!(
            "/C ping 127.0.0.1 -n 3 >nul & del /f /q \"{}\" & rmdir \"{}\"",
            uninstall_exe.display(),
            install_dir.display()
        );
        Command::new("cmd.exe")
            .raw_arg(raw)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to schedule uninstaller self-delete")?;
        Ok(())
    }
}

#[allow(unused_imports)]
pub use platform::{
    attach_parent_console_if_cli, best_effort_purge_machine_mmap_cache, create_shortcut,
    current_user_sid_string, detect_existing_installs, install_or_replace_indexd_service,
    is_elevated, launch_app, launch_app_de_elevated, query_indexd_service, relaunch_elevated,
    remove_uninstall_registry, replace_staged_indexd_and_reinstall, schedule_self_delete,
    set_autolaunch, set_window_icon_from_exe, stop_indexd_service_and_wait, stop_running_app,
    uninstall_indexd_service, wait_for_pid_exit, write_uninstall_registry,
};

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn validate_install_dir_and_purge_guard() {
        for invalid in [
            Path::new(""),
            Path::new("relative/nianova"),
            Path::new(r"C:\"),
            Path::new(r"\\server\share\nianova"),
            Path::new(r"C:\Windows"),
            Path::new(r"C:\Program Files"),
            Path::new(r"C:\Users\demo\..\nianova"),
        ] {
            assert!(
                validate_install_dir(invalid).is_err(),
                "expected validate_install_dir to reject {}",
                invalid.display()
            );
        }

        let tmp = TempDir::new().unwrap();
        let valid_dir = tmp.path().join("nianova-test");
        assert!(validate_install_dir(&valid_dir).is_ok());

        // Safe purge guard strictly requires absolute path ending with nookloom\nianova.
        let safe_data = tmp.path().join("nookloom").join("nianova");
        assert!(is_safe_purge_data_dir(&safe_data));
        fs::create_dir_all(&safe_data).unwrap();
        fs::write(safe_data.join("cache.db"), b"x").unwrap();
        assert!(purge_user_data_dir(&safe_data).unwrap());
        assert!(!safe_data.exists());

        for unsafe_dir in [
            tmp.path().to_path_buf(),
            tmp.path().join("other").join("nianova"),
            tmp.path().join("nookloom").join("other"),
            tmp.path().join("nookloom").join("nianova").join("child"),
            PathBuf::from("nookloom/nianova"),
            PathBuf::from(r"\\server\share\nookloom\nianova"),
            PathBuf::from(r"C:\a\..\nookloom\nianova"),
        ] {
            assert!(
                !is_safe_purge_data_dir(&unsafe_dir),
                "expected is_safe_purge_data_dir to reject {}",
                unsafe_dir.display()
            );
            assert!(purge_user_data_dir(&unsafe_dir).is_err());
        }

        assert!(is_safe_cmd_arg_path(Path::new(
            r"C:\Users\alice\AppData\Local\Programs\nianova\uninstall.exe"
        )));
        assert!(!is_safe_cmd_arg_path(Path::new(
            r"C:\bad&dir\uninstall.exe"
        )));
        assert!(!is_safe_cmd_arg_path(Path::new(
            r"C:\bad%dir\uninstall.exe"
        )));

        assert!(is_protected_system_path(Path::new(
            r"C:\Program Files\nianova"
        )));
        assert!(is_protected_system_path(Path::new(
            r"C:\Program Files (x86)\nianova"
        )));
        assert!(!is_protected_system_path(Path::new(
            r"C:\Program Files2\nianova"
        )));
        assert!(path_is_inside_dir(
            Path::new(r"c:\program files\nianova\nianova-indexd.exe"),
            Path::new(r"C:\Program Files\nianova")
        ));
        assert!(!path_is_inside_dir(
            Path::new(r"C:\Program Files\nianova2\nianova-indexd.exe"),
            Path::new(r"C:\Program Files\nianova")
        ));

        assert_eq!(quote_win_arg("simple"), "simple");
        assert_eq!(
            quote_win_arg(r"C:\Program Files\nianova\"),
            r#""C:\Program Files\nianova\\""#
        );
        assert!(is_valid_sid_arg("S-1-5-21-100-200-300-1001"));
        assert!(!is_valid_sid_arg("WD"));

        let qc_sample = "[SC] QueryServiceConfig SUCCESS\n        BINARY_PATH_NAME   : \"C:\\Program Files\\nianova\\nianova-indexd.exe\" --service --pipe-name foo\n";
        assert_eq!(
            parse_sc_qc_binary_path(qc_sample),
            Some(PathBuf::from(
                r"C:\Program Files\nianova\nianova-indexd.exe"
            ))
        );
        let qc_unquoted =
            "        BINARY_PATH_NAME   : C:\\nianova\\nianova-indexd.exe --service\n";
        assert_eq!(
            parse_sc_qc_binary_path(qc_unquoted),
            Some(PathBuf::from(r"C:\nianova\nianova-indexd.exe"))
        );
        assert!(parse_sc_query_is_running(
            "        STATE              : 4  RUNNING\n"
        ));
        assert!(!parse_sc_query_is_running(
            "        STATE              : 1  STOPPED\n"
        ));
    }

    fn make_fake_data_dir(root: &Path) -> PathBuf {
        let data_dir = root.join("nookloom").join("nianova");
        for sub in [
            "data",
            "config",
            "extensions",
            "logs",
            "temp",
            "cache/index",
            "cache/thumbnails",
            "cache/app-icons",
            "cache/updates",
        ] {
            let dir = data_dir.join(sub);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("sample.bin"), format!("payload:{sub}")).unwrap();
        }
        data_dir
    }

    #[test]
    fn purge_preserving_keeps_running_installer_and_removes_personal_data() {
        let tmp = TempDir::new().unwrap();
        let data_dir = make_fake_data_dir(tmp.path());
        let updates_dir = data_dir.join("cache").join("updates");
        let setup_exe = updates_dir.join("nianova-0.4.0-x64-setup.exe");
        let old_exe = updates_dir.join("nianova-0.3.0-x64-setup.exe");
        let payload = b"MZ-running-installer-image-payload";
        fs::write(&setup_exe, payload).unwrap();
        fs::write(&old_exe, b"old-installer").unwrap();
        fs::write(updates_dir.join("download.partial"), b"partial").unwrap();

        let ro_file = data_dir.join("data").join("readonly.db");
        fs::write(&ro_file, b"readonly").unwrap();
        let mut ro_perms = fs::metadata(&ro_file).unwrap().permissions();
        ro_perms.set_readonly(true);
        fs::set_permissions(&ro_file, ro_perms).unwrap();

        // Hold an open read handle to simulate the running process image usage.
        let open_image = fs::File::open(&setup_exe).unwrap();
        assert!(purge_user_data_dir_preserving(&data_dir, Some(&setup_exe)).unwrap());
        drop(open_image);

        for removed in [
            "data",
            "config",
            "extensions",
            "logs",
            "temp",
            "cache/index",
            "cache/thumbnails",
            "cache/app-icons",
        ] {
            assert!(
                !data_dir.join(removed).exists(),
                "expected {removed} to be purged"
            );
        }
        assert!(!old_exe.exists(), "sibling old installer must be removed");
        assert!(!updates_dir.join("download.partial").exists());

        assert!(data_dir.is_dir());
        assert!(updates_dir.is_dir());
        assert_eq!(fs::read(&setup_exe).unwrap(), payload);

        let cache_entries: Vec<PathBuf> = fs::read_dir(data_dir.join("cache"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(cache_entries, vec![updates_dir.clone()]);
        let update_entries: Vec<PathBuf> = fs::read_dir(&updates_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(update_entries, vec![setup_exe.clone()]);
    }

    #[test]
    fn purge_preserving_normalizes_case_slashes_and_verbatim_prefix() {
        for verbatim in [false, true] {
            let tmp = TempDir::new().unwrap();
            let data_dir = make_fake_data_dir(tmp.path());
            let setup_exe = data_dir
                .join("cache")
                .join("updates")
                .join("nianova-0.4.0-x64-setup.exe");
            fs::write(&setup_exe, b"installer-bytes").unwrap();

            let keep_arg = if verbatim {
                PathBuf::from(format!(r"\\?\{}", setup_exe.display()))
            } else {
                PathBuf::from(
                    setup_exe
                        .to_string_lossy()
                        .replace('\\', "/")
                        .to_uppercase(),
                )
            };
            assert!(purge_user_data_dir_preserving(&data_dir, Some(&keep_arg)).unwrap());
            assert!(
                setup_exe.is_file(),
                "setup exe must survive (verbatim={verbatim})"
            );
            assert_eq!(fs::read(&setup_exe).unwrap(), b"installer-bytes");
            assert!(!data_dir.join("data").exists());
            assert!(!data_dir.join("config").exists());
            assert!(!data_dir.join("cache").join("index").exists());
        }
    }

    #[test]
    fn purge_preserving_none_or_external_purges_whole_dir_and_missing_returns_false() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside-setup.exe");
        fs::write(&outside, b"outside").unwrap();

        let dir1 = make_fake_data_dir(tmp.path());
        assert!(purge_user_data_dir_preserving(&dir1, None).unwrap());
        assert!(!dir1.exists());
        assert!(!purge_user_data_dir_preserving(&dir1, None).unwrap());
        assert!(!purge_user_data_dir_preserving(&dir1, Some(&outside)).unwrap());

        let dir2 = make_fake_data_dir(tmp.path());
        assert!(purge_user_data_dir_preserving(&dir2, Some(&outside)).unwrap());
        assert!(!dir2.exists());
        assert!(outside.exists());

        let dir3 = make_fake_data_dir(tmp.path());
        assert!(purge_user_data_dir_preserving(&dir3, Some(&dir3)).unwrap());
        assert!(!dir3.exists());
    }

    #[test]
    fn purge_preserving_safety_guard_rejects_non_data_dirs_without_touching_files() {
        let tmp = TempDir::new().unwrap();
        let existing_unsafe = [
            tmp.path().to_path_buf(),
            tmp.path().join("other").join("nianova"),
            tmp.path().join("nookloom").join("other"),
        ];
        for dir in existing_unsafe {
            fs::create_dir_all(&dir).unwrap();
            let marker = dir.join("do-not-delete.txt");
            fs::write(&marker, b"sentinel").unwrap();
            assert!(purge_user_data_dir_preserving(&dir, None).is_err());
            assert!(purge_user_data_dir_preserving(&dir, Some(&marker)).is_err());
            assert!(
                marker.exists(),
                "guard must not delete {}",
                marker.display()
            );
        }

        for lexical_unsafe in [
            PathBuf::from("nookloom/nianova"),
            PathBuf::from(r"\\server\share\nookloom\nianova"),
            PathBuf::from(r"\\?\C:\Temp\nookloom\nianova"),
            PathBuf::from(r"C:\a\..\nookloom\nianova"),
            tmp.path().join("nookloom").join("nianova").join("child"),
        ] {
            assert!(purge_user_data_dir_preserving(&lexical_unsafe, None).is_err());
        }
    }

    #[test]
    fn purge_preserving_does_not_follow_junctions_outside_data_dir() {
        let tmp = TempDir::new().unwrap();
        let outside_target = tmp.path().join("outside-target");
        fs::create_dir_all(&outside_target).unwrap();
        let sentinel = outside_target.join("sentinel.txt");
        fs::write(&sentinel, b"keep-me").unwrap();

        let data_dir = make_fake_data_dir(tmp.path());
        let junction_root = data_dir.join("linked-junction");
        let junction_in_data = data_dir.join("data").join("nested-junction");
        for junction in [&junction_root, &junction_in_data] {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(junction)
                .arg(&outside_target)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "failed to create test junction");
        }

        let setup_exe = data_dir.join("cache").join("updates").join("setup.exe");
        fs::write(&setup_exe, b"exe").unwrap();
        assert!(purge_user_data_dir_preserving(&data_dir, Some(&setup_exe)).unwrap());

        assert!(!junction_root.exists());
        assert!(!data_dir.join("data").exists());
        assert!(sentinel.exists(), "junction target must NOT be deleted");
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep-me");
        assert_eq!(fs::read(&setup_exe).unwrap(), b"exe");
    }

    #[test]
    fn schedule_cleanup_temp_installer_rejects_unsafe_paths() {
        let tmp = TempDir::new().unwrap();
        let data_dir = tmp.path().join("nookloom").join("nianova");

        // data_dir not ending in nookloom\nianova.
        assert!(
            schedule_cleanup_temp_installer(
                &tmp.path().join("other").join("setup.exe"),
                &tmp.path().join("other"),
            )
            .is_err()
        );

        // exe_path outside data_dir (including sibling with shared string prefix).
        assert!(schedule_cleanup_temp_installer(&tmp.path().join("setup.exe"), &data_dir).is_err());
        assert!(
            schedule_cleanup_temp_installer(
                &tmp.path()
                    .join("nookloom")
                    .join("nianova2")
                    .join("setup.exe"),
                &data_dir,
            )
            .is_err()
        );

        // exe_path == data_dir must be rejected without spawning cmd.exe.
        assert!(
            schedule_cleanup_temp_installer(&data_dir, &data_dir).is_err(),
            "exe_path == data_dir must return Err instead of scheduling cmd.exe"
        );

        // Shell metacharacters / control characters in exe_path or parent.
        for bad in [
            "a&b.exe", "a|b.exe", "a%b.exe", "a\"b.exe", "a^b.exe", "a>b.exe", "a<b.exe",
            "a\nb.exe", "a\rb.exe",
        ] {
            assert!(
                schedule_cleanup_temp_installer(&data_dir.join("cache").join(bad), &data_dir)
                    .is_err(),
                "expected Err for dangerous component {bad:?}"
            );
        }

        // Dangerous char in an upper ancestor of data_dir (passes suffix guard, hits cmd check).
        let bad_parent_dir = tmp.path().join("p&x").join("nookloom").join("nianova");
        assert!(
            schedule_cleanup_temp_installer(
                &bad_parent_dir.join("cache").join("setup.exe"),
                &bad_parent_dir,
            )
            .is_err()
        );
    }

    #[test]
    fn schedule_cleanup_temp_installer_removes_exe_and_only_empty_parent() {
        let tmp = TempDir::new().unwrap();
        let data_dir = tmp.path().join("nookloom").join("nianova");
        let updates_dir = data_dir.join("cache").join("updates");
        fs::create_dir_all(&updates_dir).unwrap();
        let setup_exe = updates_dir.join("nianova-0.4.0-x64-setup.exe");
        fs::write(&setup_exe, b"temp installer").unwrap();

        schedule_cleanup_temp_installer(&setup_exe, &data_dir).unwrap();

        // Simulate files recreated by a newly launched app during the ping delay window.
        let recreated = updates_dir.join("recreated-by-new-app.txt");
        fs::write(&recreated, b"new data").unwrap();
        let app_data = data_dir.join("data");
        fs::create_dir_all(&app_data).unwrap();
        fs::write(app_data.join("fresh.db"), b"fresh").unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while setup_exe.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !setup_exe.exists(),
            "delayed cleanup should delete temp setup exe"
        );
        assert!(
            recreated.exists() && updates_dir.is_dir(),
            "rmdir without /s must not delete recreated files or non-empty parent"
        );
        assert!(app_data.join("fresh.db").exists());
    }

    #[test]
    fn append_installer_log_never_panics_and_timestamp_format_valid() {
        append_installer_log("unit-test: normal diagnostic message");
        append_installer_log("");
        append_installer_log("多语言日志：中文 / English / emoji 🚀 / 换行\n第二行\t制表符");
        let long_msg = "x".repeat(16 * 1024);
        append_installer_log(&long_msg);

        let ts = installer_log_timestamp();
        assert_eq!(ts.len(), 24, "unexpected timestamp format: {ts:?}");
        assert_eq!(ts.as_bytes()[4], b'-');
        assert_eq!(ts.as_bytes()[7], b'-');
        assert_eq!(ts.as_bytes()[10], b' ');
        assert_eq!(ts.as_bytes()[13], b':');
        assert_eq!(ts.as_bytes()[16], b':');
        assert_eq!(ts.as_bytes()[19], b'.');
        assert_eq!(ts.as_bytes()[23], b'Z');
        assert!(ts[..4].bytes().all(|b| b.is_ascii_digit()));
        assert!(ts[5..7].bytes().all(|b| b.is_ascii_digit()));
        assert!(ts[8..10].bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn known_folder_shortcut_and_install_paths() {
        let user_install = default_install_dir_for_scope(InstallScope::User).unwrap();
        assert!(user_install.is_absolute());
        assert!(
            user_install.ends_with(r"Programs\nianova"),
            "{user_install:?}"
        );
        if let Some(local) = local_app_data_dir() {
            assert_eq!(user_install, local.join("Programs").join("nianova"));
        }

        let system_install = default_install_dir_for_scope(InstallScope::System).unwrap();
        assert!(system_install.is_absolute());
        assert_eq!(system_install.file_name().unwrap(), "nianova");

        let data_dir = default_data_dir().unwrap();
        assert!(data_dir.is_absolute());
        assert!(data_dir.ends_with(r"nookloom\nianova"), "{data_dir:?}");

        let desktop = desktop_shortcut_path(InstallScope::User).unwrap();
        assert!(desktop.is_absolute());
        assert_eq!(desktop.file_name().unwrap(), SHORTCUT_NAME);
        if let Some(desktop_dir) = user_desktop_dir() {
            assert_eq!(desktop, desktop_dir.join(SHORTCUT_NAME));
        }

        let start_menu = start_menu_shortcut_path(InstallScope::User).unwrap();
        assert!(start_menu.is_absolute());
        assert_eq!(start_menu.file_name().unwrap(), SHORTCUT_NAME);
        // User Start Menu lives under Roaming AppData (%APPDATA%), never Local AppData.
        let roaming = roaming_app_data_dir().expect("roaming appdata");
        assert!(start_menu.starts_with(&roaming), "{start_menu:?}");
        assert_eq!(
            start_menu,
            roaming
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join(SHORTCUT_NAME)
        );
        if let Ok(appdata) = std::env::var("APPDATA") {
            assert!(
                start_menu.starts_with(appdata),
                "must use %APPDATA%: {start_menu:?}"
            );
        }
        if let Some(local) = local_app_data_dir() {
            assert_ne!(local, roaming);
            assert!(!start_menu.starts_with(local));
        }
    }

    #[test]
    fn launch_app_de_elevated_runs_simple_child_without_uac() {
        let cmd = std::env::var_os("ComSpec")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        launch_app_de_elevated(&cmd, &["/C".to_owned(), "exit 0".to_owned()])
            .expect("launch_app_de_elevated should launch cmd.exe without UAC prompt");
    }
}
