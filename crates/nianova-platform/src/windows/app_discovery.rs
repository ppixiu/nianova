//! Per-user program discovery and read-only Windows registration lookup.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::os::windows::{ffi::OsStringExt, fs::MetadataExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr;
use std::time::UNIX_EPOCH;

use nianova_ext_sdk::{FileCategory, FileEntry};
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND,
        ERROR_SUCCESS,
    },
    Storage::FileSystem::{GetDriveTypeW, GetLongPathNameW},
    System::{
        Environment::ExpandEnvironmentStringsW, Registry::*,
        SystemInformation::GetWindowsDirectoryW, WindowsProgramming::DRIVE_REMOTE,
    },
};

use super::{FILE_ATTRIBUTE_REPARSE_POINT, normalize_data_root, path_to_wide_null};
use crate::{
    AppDiscoveryBatch, AppDiscoveryOptions, AppDiscoveryPath, AppDiscoverySource, AppLaunchTarget,
    BuiltinAppScope, DiscoveredApp, DiscoveredAppTarget, merge_app_discovery,
};

#[derive(Default)]
pub(super) struct RegisteredApps {
    pub executables: Vec<PathBuf>,
    pub install_dirs: Vec<PathBuf>,
    pub incomplete: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppDirectory {
    StartMenu,
    Install,
    System,
}

pub(super) fn discover_files(
    options: &AppDiscoveryOptions,
    registered: RegisteredApps,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
) -> Vec<DiscoveredApp> {
    merge_app_discovery(&discover_batches(options, Some(registered), permit))
}

pub(super) fn discover_batches(
    options: &AppDiscoveryOptions,
    registered: Option<RegisteredApps>,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
) -> Vec<AppDiscoveryBatch> {
    let mut batches = Vec::new();
    let mut install_roots: Vec<_> = options.install_roots.iter().collect();
    if let Some(registered) = &registered {
        install_roots.extend(&registered.install_dirs);
    }
    for (roots, kind) in [
        (options.start_menu.iter().collect(), AppDirectory::StartMenu),
        (install_roots, AppDirectory::Install),
        (options.system_dir.iter().collect(), AppDirectory::System),
    ] {
        let mut scanned = HashSet::new();
        for root in roots {
            let key = normalize_data_root(root);
            if !scanned.insert(key.clone()) {
                continue;
            }
            let source = match kind {
                AppDirectory::StartMenu => AppDiscoverySource::StartMenu(key.into()),
                AppDirectory::Install => AppDiscoverySource::Install(key.into()),
                AppDirectory::System => AppDiscoverySource::System(key.into()),
            };
            let mut entries = Vec::new();
            let complete = scan_directory(root, kind, permit, &mut entries);
            batches.push(AppDiscoveryBatch {
                source,
                entries,
                complete,
            });
        }
    }
    if let Some(registered) = registered {
        let mut entries = Vec::new();
        for exe in registered.executables {
            let Some(parent) = exe.parent() else { continue };
            if let Some(meta) = file_metadata(&exe).filter(|m| m.is_file())
                && path_allowed(&exe, &meta, permit)
            {
                add_file(
                    parent,
                    &exe,
                    &meta,
                    AppDirectory::Install,
                    &mut entries,
                    permit,
                );
            }
        }
        batches.push(AppDiscoveryBatch {
            source: AppDiscoverySource::Registry,
            entries,
            complete: !registered.incomplete,
        });
    }
    batches
}

pub(super) fn file_metadata(path: &Path) -> Option<Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0).then_some(meta)
}

fn allowed(
    path: &Path,
    metadata: &Metadata,
    is_root: bool,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
) -> bool {
    permit(&AppDiscoveryPath {
        path,
        metadata,
        is_root,
    })
}

pub(super) fn path_allowed(
    path: &Path,
    meta: &Metadata,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
) -> bool {
    allowed(path, meta, false, permit)
        && path
            .ancestors()
            .skip(1)
            .take_while(|p| p.file_name().is_some())
            .all(|p| file_metadata(p).is_some_and(|m| allowed(p, &m, false, permit)))
}

fn scan_directory(
    root: &Path,
    kind: AppDirectory,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
    apps: &mut Vec<DiscoveredApp>,
) -> bool {
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(err) => return err.kind() == std::io::ErrorKind::NotFound,
    };
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !metadata.is_dir()
        || !allowed(root, &metadata, true, permit)
    {
        return true;
    }
    let mut complete = true;
    let mut pending = vec![(root.to_owned(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => {
                complete &= err.kind() == std::io::ErrorKind::NotFound;
                continue;
            }
        };
        for item in entries {
            let Ok(item) = item else {
                complete = false;
                continue;
            };
            let path = item.path();
            let meta = match item.metadata() {
                Ok(meta) => meta,
                Err(err) => {
                    complete &= err.kind() == std::io::ErrorKind::NotFound;
                    continue;
                }
            };
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || !allowed(&path, &meta, false, permit)
            {
                continue;
            }
            if meta.is_dir() {
                let stop = kind == AppDirectory::System
                    || (kind == AppDirectory::Install
                        && (depth >= 8
                            || matches!(
                                item.file_name()
                                    .to_string_lossy()
                                    .to_ascii_lowercase()
                                    .as_str(),
                                "cache" | "caches" | "updates" | "updater" | "temp"
                            )));
                if !stop {
                    pending.push((path, depth + 1));
                }
            } else if meta.is_file() {
                add_file(root, &path, &meta, kind, apps, permit);
            }
        }
    }
    complete
}

fn add_file(
    root: &Path,
    path: &Path,
    meta: &Metadata,
    kind: AppDirectory,
    apps: &mut Vec<DiscoveredApp>,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
) {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if ext != "exe" && !(kind == AppDirectory::StartMenu && matches!(ext.as_str(), "lnk" | "url")) {
        return;
    }
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    if !launchable_name(&name) {
        return;
    }
    let mut launch_target = None;
    if ext == "lnk"
        && let Some((target, arguments)) = super::shell_apps::shortcut_target(path)
    {
        if !target
            .file_stem()
            .is_some_and(|stem| launchable_name(&stem.to_string_lossy()))
        {
            return;
        }
        launch_target = checked_launch_target(target, arguments, permit);
        if launch_target.is_none() {
            return;
        }
    }
    let (is_hidden, is_system) = AppDiscoveryPath {
        path,
        metadata: meta,
        is_root: false,
    }
    .attributes();
    let modified_ts = file_timestamp(meta.modified());
    let activity_ts = modified_ts.max(file_timestamp(meta.created())).max(
        launch_target
            .as_ref()
            .map_or(0, |target| target.activity_ts),
    );
    apps.push(DiscoveredApp {
        scope: if kind == AppDirectory::System {
            BuiltinAppScope::SystemTools
        } else {
            BuiltinAppScope::InstalledApps
        },
        root: root.to_owned(),
        launch_target,
        activity_ts,
        target: DiscoveredAppTarget::File(FileEntry {
            id: 0,
            name: name.into_owned(),
            path: path.to_string_lossy().into_owned(),
            parent_dir: path.parent().unwrap_or(root).to_string_lossy().into_owned(),
            extension: ext,
            category: FileCategory::App,
            size_bytes: meta.len(),
            modified_ts,
            is_dir: false,
            is_hidden,
            is_system,
        }),
    });
}

fn file_timestamp(time: std::io::Result<std::time::SystemTime>) -> i64 {
    time.ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or_default()
}

pub(super) fn activity_timestamp(meta: &Metadata) -> i64 {
    file_timestamp(meta.modified()).max(file_timestamp(meta.created()))
}

pub(super) fn launchable_name(name: &str) -> bool {
    let key = name.trim().to_ascii_lowercase();
    let uninstall_action = key.starts_with("uninstall ") || key.starts_with("卸载");
    let inno_uninstaller = key.strip_prefix("unins").is_some_and(|number| {
        number.len() == 3 && number.bytes().all(|byte| byte.is_ascii_digit())
    });
    // Product names can contain "uninstall", including names such as HiBit Uninstaller.
    !uninstall_action
        && !inno_uninstaller
        && !matches!(
            key.as_str(),
            "uninstall" | "uninst" | "update" | "updater" | "setup"
        )
}

pub(super) fn checked_launch_target(
    path: PathBuf,
    arguments: Option<String>,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
) -> Option<AppLaunchTarget> {
    let (metadata, resolved_path) = if let Some(metadata) = file_metadata(&path)
        && path_allowed(&path, &metadata, permit)
    {
        (metadata, None)
    } else {
        // A known local shortcut may cross a junction. Check the original paths
        // and the resolved executable without ever enumerating the junction.
        let resolved = crate::volumes::normal_drive_path(&fs::canonicalize(&path).ok()?);
        if !local_drive_path(&resolved) {
            return None;
        }
        let metadata = file_metadata(&resolved)?;
        if !path_allowed(&resolved, &metadata, permit)
            || !allowed(&path, &metadata, false, permit)
            || !path
                .ancestors()
                .skip(1)
                .take_while(|p| p.file_name().is_some())
                .all(|parent| {
                    fs::metadata(parent).is_ok_and(|meta| allowed(parent, &meta, false, permit))
                })
        {
            return None;
        }
        (metadata, Some(resolved))
    };
    if !metadata.is_file() {
        return None;
    }
    let (is_hidden, is_system) = AppDiscoveryPath {
        path: &path,
        metadata: &metadata,
        is_root: false,
    }
    .attributes();
    Some(AppLaunchTarget {
        path,
        resolved_path,
        activity_ts: activity_timestamp(&metadata),
        arguments,
        size_bytes: metadata.len(),
        is_hidden,
        is_system,
    })
}

pub(super) fn local_drive_path(path: &Path) -> bool {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return false;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || components.next() != Some(Component::RootDir)
        || !components.all(|c| matches!(c, Component::Normal(_)))
    {
        return false;
    }
    let Some(root) = path
        .ancestors()
        .find(|p| p.has_root() && p.file_name().is_none())
    else {
        return false;
    };
    path_to_wide_null(root).is_ok_and(|wide| {
        // The input is an absolute drive root encoded as a NUL-terminated Windows path.
        (unsafe { GetDriveTypeW(wide.as_ptr()) }) != DRIVE_REMOTE
    })
}

pub(crate) fn expand_app_short_path(path: &Path) -> Option<PathBuf> {
    let has_short_component = path.components().any(|component| {
        let Component::Normal(name) = component else {
            return false;
        };
        name.to_str().is_some_and(|name| {
            let (stem, extension) = name.split_once('.').unwrap_or((name, ""));
            stem.chars().count() <= 8
                && extension.chars().count() <= 3
                && !extension.contains('.')
                && stem.rsplit_once('~').is_some_and(|(_, suffix)| {
                    !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
    });
    if !has_short_component || !local_drive_path(path) {
        return None;
    }

    let wide = path_to_wide_null(path).ok()?;
    let mut buffer = [0; 260];
    // The input is NUL-terminated and the buffer length is in UTF-16 code units.
    let len = unsafe { GetLongPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    match len as usize {
        0 => None,
        len if len < buffer.len() => Some(PathBuf::from(OsString::from_wide(&buffer[..len]))),
        required => {
            // On insufficient space, the returned size includes the terminating NUL.
            let mut buffer = vec![0; required];
            let len = unsafe {
                GetLongPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32)
            } as usize;
            (len > 0 && len < buffer.len())
                .then(|| PathBuf::from(OsString::from_wide(&buffer[..len])))
        }
    }
}

pub(super) fn is_install_directory(path: &Path, broad_roots: &[PathBuf]) -> bool {
    if path.file_name().is_none() || !local_drive_path(path) {
        return false;
    }
    let prefix = normalize_data_root(path);
    !broad_roots.iter().any(|b| normalize_data_root(b) == prefix)
        && path
            .ancestors()
            .take_while(|p| p.file_name().is_some())
            .all(|p| file_metadata(p).is_some_and(|m| m.is_dir()))
}

struct RegistryKey(HKEY);
impl Drop for RegistryKey {
    fn drop(&mut self) {
        // This handle was opened by RegOpenKeyExW and is owned by this value.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

impl RegistryKey {
    fn open(parent: HKEY, path: &[u16], access: REG_SAM_FLAGS) -> Result<Self, u32> {
        let mut key = ptr::null_mut();
        // The Windows paths and enum names passed here are NUL-terminated.
        let result = unsafe { RegOpenKeyExW(parent, path.as_ptr(), 0, access, &mut key) };
        if result != ERROR_SUCCESS {
            return Err(result);
        }
        Ok(Self(key))
    }

    fn read_path(&self, name: &[u16]) -> Option<PathBuf> {
        const FLAGS: REG_ROUTINE_FLAGS = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        let mut bytes = 0;
        let mut kind = 0;
        let status = unsafe {
            RegGetValueW(
                self.0,
                ptr::null(),
                name.as_ptr(),
                FLAGS,
                &mut kind,
                ptr::null_mut(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS || !(2..=65_536).contains(&bytes) || bytes % 2 != 0 {
            return None;
        }
        let mut wide = vec![0u16; bytes as usize / 2];
        let status = unsafe {
            RegGetValueW(
                self.0,
                ptr::null(),
                name.as_ptr(),
                FLAGS,
                &mut kind,
                wide.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let end = wide.iter().position(|&u| u == 0)?;
        if wide[end..].iter().any(|&u| u != 0) {
            return None;
        }
        if kind == REG_EXPAND_SZ {
            let required = unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), ptr::null_mut(), 0) };
            if !(1..=32_768).contains(&required) {
                return None;
            }
            let mut expanded = vec![0; required as usize];
            let written = unsafe {
                ExpandEnvironmentStringsW(wide.as_ptr(), expanded.as_mut_ptr(), required)
            };
            if written == 0 || written > required {
                return None;
            }
            expanded.truncate(written as usize - 1);
            wide = expanded;
        } else {
            wide.truncate(end);
        }
        let value = OsString::from_wide(&wide);
        let decoded = value.to_str()?.trim();
        let decoded = decoded
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(decoded);
        let path = PathBuf::from(decoded);
        local_drive_path(&path).then_some(path)
    }
}

pub(super) fn registered_apps() -> RegisteredApps {
    let mut system = vec![0u16; 32_768];
    let size = unsafe { GetWindowsDirectoryW(system.as_mut_ptr(), system.len() as u32) } as usize;
    let mut broad_roots = Vec::new();
    if (1..system.len()).contains(&size) {
        let dir = PathBuf::from(OsString::from_wide(&system[..size]));
        broad_roots.extend([dir.join("System32"), dir.join("SysWOW64"), dir]);
    }
    broad_roots.extend(
        ["ProgramData", "USERPROFILE", "LOCALAPPDATA", "APPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from),
    );
    let mut result = RegisteredApps::default();
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            for (subkey, executable) in [
                (r"Software\Microsoft\Windows\CurrentVersion\App Paths", true),
                (
                    r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
                    false,
                ),
            ] {
                let wide: Vec<_> = subkey.encode_utf16().chain([0]).collect();
                let key = match RegistryKey::open(hive, &wide, KEY_READ | view) {
                    Ok(key) => key,
                    Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => continue,
                    Err(_) => {
                        result.incomplete = true;
                        continue;
                    }
                };
                let value: Vec<_> = if executable { "" } else { "InstallLocation" }
                    .encode_utf16()
                    .chain([0])
                    .collect();
                for index in 0..16_384 {
                    let mut name = [0u16; 256];
                    let mut len = name.len() as u32;
                    let status = unsafe {
                        RegEnumKeyExW(
                            key.0,
                            index,
                            name.as_mut_ptr(),
                            &mut len,
                            ptr::null(),
                            ptr::null_mut(),
                            ptr::null_mut(),
                            ptr::null_mut(),
                        )
                    };
                    if status == ERROR_NO_MORE_ITEMS {
                        break;
                    }
                    if status != ERROR_SUCCESS {
                        result.incomplete = true;
                        if status == ERROR_MORE_DATA {
                            continue;
                        }
                        break;
                    }
                    result.incomplete |= index == 16_383;
                    let child = match RegistryKey::open(key.0, &name, KEY_READ | view) {
                        Ok(child) => child,
                        Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => continue,
                        Err(_) => {
                            result.incomplete = true;
                            continue;
                        }
                    };
                    let Some(path) = child.read_path(&value) else {
                        continue;
                    };
                    if executable {
                        result.executables.push(path);
                    } else if is_install_directory(&path, &broad_roots) {
                        result.install_dirs.push(path);
                    }
                }
            }
        }
    }
    result
}
