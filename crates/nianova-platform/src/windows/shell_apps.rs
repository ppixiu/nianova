//! AppsFolder and shortcut metadata for the current Windows user.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr;

use nianova_ext_sdk::{NianovaError, Result};
use windows::Win32::Foundation::{PROPERTYKEY, SIZE};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_Link_Arguments, PKEY_Link_TargetParsingPath,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2,
    IShellItemImageFactory, IShellLinkW, KNOWN_FOLDER_FLAG, SEE_MASK_IDLIST,
    SHCreateItemFromParsingName, SHELLEXECUTEINFOW, SHGetIDListFromObject, SHGetKnownFolderItem,
    SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY, SIIGBF, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    SIIGBF_RESIZETOFIT, SLGP_RAWPATH, ShellExecuteExW, ShellLink,
};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
use windows_sys::Win32::Storage::Packaging::Appx::{
    FindPackagesByPackageFamily, GetPackagePathByFullName, PACKAGE_FILTER_HEAD,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;

use super::app_discovery::{
    activity_timestamp, checked_launch_target, launchable_name, local_drive_path,
};
use super::{ComInitGuard, PidlGuard, path_to_wide_null};
use crate::{
    AppDiscoveryBatch, AppDiscoveryPath, AppDiscoverySource, BuiltinAppScope, DiscoveredApp,
    DiscoveredAppTarget,
};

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

fn item_string(item: &IShellItem2, key: &PROPERTYKEY) -> Option<OsString> {
    shell_string(unsafe { item.GetString(key) }.ok()?)
}

fn app_id(item: &IShellItem) -> Option<String> {
    let item: IShellItem2 = item.cast().ok()?;
    item_string(&item, &PKEY_AppUserModel_ID)?
        .into_string()
        .ok()
}

fn package_directory(aumid: &str) -> Option<PathBuf> {
    let (family, _) = aumid.split_once('!')?;
    let family: Vec<_> = family.encode_utf16().chain([0]).collect();
    let mut count = 0;
    let mut len = 0;
    let status = unsafe {
        FindPackagesByPackageFamily(
            family.as_ptr(),
            PACKAGE_FILTER_HEAD,
            &mut count,
            ptr::null_mut(),
            &mut len,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if status != ERROR_INSUFFICIENT_BUFFER
        || count == 0
        || count > 64
        || !(1..=32_768).contains(&len)
    {
        return None;
    }
    let mut names = vec![ptr::null_mut(); count as usize];
    let mut buf = vec![0u16; len as usize];
    if unsafe {
        FindPackagesByPackageFamily(
            family.as_ptr(),
            PACKAGE_FILTER_HEAD,
            &mut count,
            names.as_mut_ptr(),
            &mut len,
            buf.as_mut_ptr(),
            ptr::null_mut(),
        )
    } != ERROR_SUCCESS
        || count == 0
    {
        return None;
    }
    for &name in names.iter().take(count as usize) {
        if name.is_null() {
            continue;
        }
        let mut path_len = 0;
        if unsafe { GetPackagePathByFullName(name, &mut path_len, ptr::null_mut()) }
            != ERROR_INSUFFICIENT_BUFFER
            || !(2..=32_768).contains(&path_len)
        {
            continue;
        }
        let mut path = vec![0u16; path_len as usize];
        if unsafe { GetPackagePathByFullName(name, &mut path_len, path.as_mut_ptr()) }
            != ERROR_SUCCESS
            || path_len == 0
        {
            continue;
        }
        let Some(end) = path.iter().position(|u| *u == 0) else {
            continue;
        };
        let path = PathBuf::from(OsString::from_wide(&path[..end]));
        if local_drive_path(&path) {
            return Some(path);
        }
    }
    None
}

pub(super) fn icon_png(aumid: &str, target_px: u32) -> Result<Option<Vec<u8>>> {
    let _com = ComInitGuard::init_sta()?;
    let parsing = format!("shell:AppsFolder\\{aumid}");
    let parsing_wide: Vec<u16> = parsing.encode_utf16().chain(std::iter::once(0)).collect();
    let direct = unsafe {
        SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(
            PCWSTR(parsing_wide.as_ptr()),
            None,
        )
    };
    let factory = match direct {
        Ok(factory) => Some(factory),
        Err(_) => {
            let mut found = None;
            each_item(|item| {
                if app_id(&item).is_some_and(|id| id.eq_ignore_ascii_case(aumid)) {
                    found = item.cast::<IShellItemImageFactory>().ok();
                    false
                } else {
                    true
                }
            })
            .map_err(platform_error)?;
            found
        }
    };
    let Some(factory) = factory else {
        return Ok(None);
    };
    for flags in [
        SIIGBF_BIGGERSIZEOK | SIIGBF_RESIZETOFIT,
        SIIGBF_RESIZETOFIT,
        SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT,
        SIIGBF(0),
    ] {
        if let Ok(hbmp) = unsafe {
            factory.GetImage(
                SIZE {
                    cx: target_px as i32,
                    cy: target_px as i32,
                },
                flags,
            )
        } && !hbmp.0.is_null()
        {
            let guard = super::HBitmapGuard(hbmp.0);
            if let Ok(Some(bytes)) = super::hbitmap_to_png(guard.0, target_px) {
                return Ok(Some(bytes));
            }
        }
    }
    Ok(None)
}

pub(super) fn shortcut_icon_location(path: &Path) -> Option<(PathBuf, i32)> {
    let _guard = ComInitGuard::init_sta().ok()?;
    let wide = path_to_wide_null(path).ok()?;
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
        let mut buf = vec![0u16; 32_768];
        let mut icon_index = 0i32;
        link.GetIconLocation(&mut buf, &mut icon_index).ok()?;
        let raw = read_link_value(&buf)?;
        if raw.is_empty() {
            return None;
        }
        let raw_wide: Vec<u16> = raw.encode_wide().chain(std::iter::once(0)).collect();
        let expand = windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
        let needed = expand(raw_wide.as_ptr(), ptr::null_mut(), 0);
        if !(1..=32_768).contains(&needed) {
            return None;
        }
        let mut expanded = vec![0u16; needed as usize];
        let written = expand(raw_wide.as_ptr(), expanded.as_mut_ptr(), needed);
        if written == 0 || written > needed {
            return None;
        }
        let end = expanded
            .iter()
            .position(|u| *u == 0)
            .unwrap_or(written as usize);
        let expanded = PathBuf::from(OsString::from_wide(&expanded[..end]));
        if expanded.as_os_str().is_empty() {
            return None;
        }
        Some((expanded, icon_index))
    }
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

pub(super) fn discover(permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool) -> AppDiscoveryBatch {
    let mut batch = AppDiscoveryBatch {
        source: AppDiscoverySource::AppsFolder,
        entries: Vec::new(),
        complete: false,
    };
    let Ok(_com) = ComInitGuard::init_sta() else {
        return batch;
    };
    batch.complete = each_item(|item| {
        if let Some(app) = discover_item(&item, permit) {
            batch.entries.push(app);
        }
        true
    })
    .is_ok();
    batch
}

fn discover_item(
    item: &IShellItem,
    permit: &dyn Fn(&AppDiscoveryPath<'_>) -> bool,
) -> Option<DiscoveredApp> {
    let properties: IShellItem2 = item.cast().ok()?;
    let aumid = item_string(&properties, &PKEY_AppUserModel_ID)?
        .into_string()
        .ok()?;
    let name = shell_string(unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }.ok()?)?;
    let name = name.to_string_lossy();
    if !launchable_name(&name) {
        return None;
    }
    let (root, launch_target) = if let Some(root) = package_directory(&aumid) {
        (root, None)
    } else {
        let file_path = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
            .ok()
            .and_then(shell_string)
            .map(PathBuf::from);
        let link_target = item_string(&properties, &PKEY_Link_TargetParsingPath).map(PathBuf::from);
        let has_link_target = link_target.is_some();
        let arguments = item_string(&properties, &PKEY_Link_Arguments)
            .and_then(|value| value.into_string().ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let path = link_target
            .or_else(|| file_path.clone())
            .filter(|path| local_drive_path(path))?;
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            || !path
                .file_stem()
                .is_some_and(|stem| launchable_name(&stem.to_string_lossy()))
        {
            return None;
        }
        let root = path.parent()?.to_owned();
        let arguments = arguments
            .or_else(|| (has_link_target || file_path.as_ref() == Some(&path)).then(String::new));
        (root, Some(checked_launch_target(path, arguments, permit)?))
    };
    let activity_ts = launch_target.as_ref().map_or_else(
        || {
            std::fs::metadata(&root)
                .ok()
                .as_ref()
                .map_or(0, activity_timestamp)
        },
        |target| target.activity_ts,
    );
    Some(DiscoveredApp {
        target: DiscoveredAppTarget::Shell {
            aumid,
            display_name: name.into_owned(),
        },
        root,
        launch_target,
        activity_ts,
        scope: BuiltinAppScope::InstalledApps,
    })
}

pub(super) fn shortcut_target(path: &Path) -> Option<(PathBuf, Option<String>)> {
    let _guard = ComInitGuard::init_sta().ok()?;
    let wide = path_to_wide_null(path).ok()?;
    // Load link metadata without resolving remote targets or invoking its verb.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
        let mut buf = vec![0u16; 32_768];
        link.GetPath(&mut buf, ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()?;
        let target = PathBuf::from(read_link_value(&buf)?);
        if !local_drive_path(&target) {
            return None;
        }
        let args = (|| {
            buf.fill(0);
            link.GetWorkingDirectory(&mut buf).ok()?;
            let working = PathBuf::from(read_link_value(&buf)?);
            if !working.as_os_str().is_empty()
                && !target.parent().is_some_and(|parent| {
                    super::normalize_data_root(parent) == super::normalize_data_root(&working)
                })
            {
                return None;
            }
            buf.fill(0);
            link.GetArguments(&mut buf).ok()?;
            read_link_value(&buf)?.into_string().ok()
        })();
        Some((target, args))
    }
}

fn read_link_value(buf: &[u16]) -> Option<OsString> {
    let len = buf.iter().position(|u| *u == 0)?;
    Some(OsString::from_wide(&buf[..len]))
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
    let item = matched.ok_or_else(|| NianovaError::Platform("该应用已不可用".into()))?;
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

fn platform_error(err: windows::core::Error) -> NianovaError {
    NianovaError::Platform(err.to_string())
}
