//! AppsFolder and shortcut metadata for the current Windows user.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr;

use nianlai_ext_sdk::{NianlaiError, Result};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2, IShellLinkW,
    KNOWN_FOLDER_FLAG, SEE_MASK_IDLIST, SHELLEXECUTEINFOW, SHGetIDListFromObject,
    SHGetKnownFolderItem, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY, SLGP_RAWPATH, ShellExecuteExW,
    ShellLink,
};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
use windows_sys::Win32::Storage::Packaging::Appx::{
    GetPackagePathByFullName, GetPackagesByPackageFamily,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;

use super::app_discovery::{file_metadata, local_drive_path, path_allowed};
use super::{ComInitGuard, PidlGuard, path_to_wide_null};
use crate::{AppDiscoveryPath, BuiltinAppScope, DiscoveredApp, DiscoveredAppTarget};

fn shell_string(value: PWSTR) -> Option<OsString> {
    if value.0.is_null() {
        return None;
    }
    // Shell allocates the NUL-terminated string with the COM task allocator.
    unsafe {
        let result = OsString::from_wide(value.as_wide());
        CoTaskMemFree(value.0.cast());
        (!result.is_empty()).then_some(result)
    }
}

fn apps_folder() -> windows::core::Result<IEnumShellItems> {
    // Bind the current user's AppsFolder to its documented enumerator.
    unsafe {
        let folder: IShellItem =
            SHGetKnownFolderItem(&FOLDERID_AppsFolder, KNOWN_FOLDER_FLAG(0), None)?;
        folder.BindToHandler(None, &BHID_EnumItems)
    }
}

fn app_id(item: &IShellItem) -> Option<String> {
    let item: IShellItem2 = item.cast().ok()?;
    shell_string(unsafe { item.GetString(&PKEY_AppUserModel_ID) }.ok()?)?
        .into_string()
        .ok()
}

fn package_directory(aumid: &str) -> Option<PathBuf> {
    let (family, _) = aumid.split_once('!')?;
    let family: Vec<_> = family.encode_utf16().chain([0]).collect();
    let mut count = 0;
    let mut len = 0;
    let status = unsafe {
        GetPackagesByPackageFamily(
            family.as_ptr(),
            &mut count,
            ptr::null_mut(),
            &mut len,
            ptr::null_mut(),
        )
    };
    if status != ERROR_INSUFFICIENT_BUFFER || count != 1 || !(1..=32_768).contains(&len) {
        return None;
    }
    let mut names = [ptr::null_mut()];
    let mut buf = vec![0u16; len as usize];
    if unsafe {
        GetPackagesByPackageFamily(
            family.as_ptr(),
            &mut count,
            names.as_mut_ptr(),
            &mut len,
            buf.as_mut_ptr(),
        )
    } != ERROR_SUCCESS
        || count != 1
        || names[0].is_null()
    {
        return None;
    }
    let mut path_len = 0;
    if unsafe { GetPackagePathByFullName(names[0], &mut path_len, ptr::null_mut()) }
        != ERROR_INSUFFICIENT_BUFFER
        || !(2..=32_768).contains(&path_len)
    {
        return None;
    }
    let mut path = vec![0u16; path_len as usize];
    if unsafe { GetPackagePathByFullName(names[0], &mut path_len, path.as_mut_ptr()) }
        != ERROR_SUCCESS
        || path_len == 0
    {
        return None;
    }
    let end = path.iter().position(|u| *u == 0)?;
    let path = PathBuf::from(OsString::from_wide(&path[..end]));
    local_drive_path(&path).then_some(path)
}

fn each_item(mut visit: impl FnMut(IShellItem) -> bool) -> windows::core::Result<()> {
    let items = apps_folder()?;
    loop {
        let mut slot = [None];
        let mut fetched = 0;
        unsafe {
            items.Next(&mut slot, Some(&mut fetched))?;
        }
        let Some(item) = slot[0].take() else {
            return Ok(());
        };
        if !visit(item) {
            return Ok(());
        }
    }
}

pub(super) fn discover(permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool) -> Vec<DiscoveredApp> {
    let Ok(_com) = ComInitGuard::init_sta() else {
        return Vec::new();
    };
    let mut apps = Vec::new();
    let _ = each_item(|item| {
        let Some(aumid) = app_id(&item) else {
            return true;
        };
        let display_name = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }
            .ok()
            .and_then(shell_string);
        let Some(display_name) = display_name else {
            return true;
        };
        let launch_path = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
            .ok()
            .and_then(shell_string)
            .map(PathBuf::from)
            .filter(|p| local_drive_path(p));
        let root = if let Some(path) = &launch_path {
            if !file_metadata(path).is_some_and(|meta| path_allowed(path, &meta, permit)) {
                return true;
            }
            path.parent().map(Path::to_owned)
        } else {
            package_directory(&aumid)
        };
        let Some(root) = root else { return true };
        apps.push(DiscoveredApp {
            target: DiscoveredAppTarget::Shell {
                aumid,
                display_name: display_name.to_string_lossy().into_owned(),
            },
            root,
            launch_path,
            scope: BuiltinAppScope::InstalledApps,
        });
        true
    });
    apps
}

pub(super) fn shortcut_target(path: &Path) -> Option<PathBuf> {
    let _guard = ComInitGuard::init_sta().ok()?;
    let wide = path_to_wide_null(path).ok()?;
    // Load link metadata without resolving remote targets or invoking its verb.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
        let mut target = vec![0u16; 32_768];
        link.GetPath(&mut target, ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()?;
        let len = target.iter().position(|u| *u == 0)?;
        let target = PathBuf::from(OsString::from_wide(&target[..len]));
        local_drive_path(&target).then_some(target)
    }
}

pub(super) fn launch(aumid: &str) -> Result<()> {
    let _com = ComInitGuard::init_sta()?;
    let mut matched = None;
    each_item(|item| {
        if app_id(&item).is_some_and(|id| id.eq_ignore_ascii_case(aumid)) {
            matched = Some(item);
            false
        } else {
            true
        }
    })
    .map_err(platform_error)?;
    let item = matched.ok_or_else(|| NianlaiError::Platform("该应用已不可用".into()))?;
    // Use the PIDL returned by the current user shell item, retaining ownership until return.
    let pidl = PidlGuard(
        unsafe { SHGetIDListFromObject(&item) }
            .map_err(platform_error)?
            .cast(),
    );
    let mut shell = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_IDLIST,
        lpIDList: pidl.0.cast(),
        nShow: 1,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut shell) }.map_err(platform_error)
}

fn platform_error(err: windows::core::Error) -> NianlaiError {
    NianlaiError::Platform(err.to_string())
}
