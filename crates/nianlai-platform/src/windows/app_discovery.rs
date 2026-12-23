//! Per-user program discovery and read-only Windows registration lookup.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::os::windows::{ffi::OsStringExt, fs::MetadataExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr;
use std::time::UNIX_EPOCH;

use nianlai_ext_sdk::{FileCategory, FileEntry};
use windows_sys::Win32::{
    Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS},
    Storage::FileSystem::GetDriveTypeW,
    System::{
        Environment::ExpandEnvironmentStringsW, Registry::*,
        SystemInformation::GetWindowsDirectoryW, WindowsProgramming::DRIVE_REMOTE,
    },
};

use super::{FILE_ATTRIBUTE_REPARSE_POINT, normalize_data_root, path_to_wide_null};
use crate::{
    AppDiscoveryOptions, AppDiscoveryPath, BuiltinAppScope, DiscoveredApp, DiscoveredAppTarget,
};

#[derive(Default)]
pub(super) struct RegisteredApps {
    pub executables: Vec<PathBuf>,
    pub install_dirs: Vec<PathBuf>,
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
    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    for (roots, kind) in [
        (options.start_menu.as_slice(), AppDirectory::StartMenu),
        (options.install_roots.as_slice(), AppDirectory::Install),
        (options.system_dir.as_slice(), AppDirectory::System),
        (registered.install_dirs.as_slice(), AppDirectory::Install),
    ] {
        let mut scanned = HashSet::new();
        for root in roots {
            if scanned.insert(normalize_data_root(root)) {
                scan_directory(root, kind, permit, &mut seen, &mut apps);
            }
        }
    }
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
                &mut seen,
                &mut apps,
                permit,
            );
        }
    }
    apps.sort_by_cached_key(|app| {
        (
            app.file().expect("filesystem entry").name.to_lowercase(),
            app.file().expect("filesystem entry").path.to_lowercase(),
        )
    });
    for (idx, app) in apps.iter_mut().enumerate() {
        if let DiscoveredAppTarget::File(entry) = &mut app.target {
            entry.id = idx as u64 + 1;
        }
    }
    apps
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
    seen: &mut HashSet<String>,
    apps: &mut Vec<DiscoveredApp>,
) {
    if !file_metadata(root).is_some_and(|m| m.is_dir() && allowed(root, &m, true, permit)) {
        return;
    }
    let mut pending = vec![(root.to_owned(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for item in entries.flatten() {
            let path = item.path();
            let Some(meta) = file_metadata(&path).filter(|m| allowed(&path, m, false, permit))
            else {
                continue;
            };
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
                add_file(root, &path, &meta, kind, seen, apps, permit);
            }
        }
    }
}

fn add_file(
    root: &Path,
    path: &Path,
    meta: &Metadata,
    kind: AppDirectory,
    seen: &mut HashSet<String>,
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
    let key = name.to_ascii_lowercase();
    if key.contains("uninstall")
        || key.contains("卸载")
        || matches!(key.as_str(), "update" | "updater" | "unins000" | "setup")
    {
        return;
    }
    let launch_path = if ext == "lnk" {
        super::shell_apps::shortcut_target(path)
    } else {
        None
    };
    if let Some(target) = &launch_path
        && !file_metadata(target).is_some_and(|meta| path_allowed(target, &meta, permit))
    {
        return;
    }
    if !seen.insert(normalize_data_root(path)) {
        return;
    }
    let (is_hidden, is_system) = AppDiscoveryPath {
        path,
        metadata: meta,
        is_root: false,
    }
    .attributes();
    apps.push(DiscoveredApp {
        scope: if kind == AppDirectory::System {
            BuiltinAppScope::SystemTools
        } else {
            BuiltinAppScope::InstalledApps
        },
        root: root.to_owned(),
        launch_path,
        target: DiscoveredAppTarget::File(FileEntry {
            id: 0,
            name: name.into_owned(),
            path: path.to_string_lossy().into_owned(),
            parent_dir: path.parent().unwrap_or(root).to_string_lossy().into_owned(),
            extension: ext,
            category: FileCategory::App,
            size_bytes: meta.len(),
            modified_ts: meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64),
            is_dir: false,
            is_hidden,
            is_system,
        }),
    });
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
    fn open(parent: HKEY, path: &[u16], access: REG_SAM_FLAGS) -> Option<Self> {
        let mut key = ptr::null_mut();
        // The Windows paths and enum names passed here are NUL-terminated.
        (unsafe { RegOpenKeyExW(parent, path.as_ptr(), 0, access, &mut key) } == ERROR_SUCCESS)
            .then_some(())?;
        Some(Self(key))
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
                let Some(key) = RegistryKey::open(hive, &wide, KEY_READ | view) else {
                    continue;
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
                    if status == ERROR_MORE_DATA {
                        continue;
                    }
                    if status != ERROR_SUCCESS {
                        break;
                    }
                    let Some(child) = RegistryKey::open(key.0, &name, KEY_READ | view) else {
                        continue;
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
