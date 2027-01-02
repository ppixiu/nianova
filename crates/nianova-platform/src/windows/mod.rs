//! Windows implementations of Nianova platform traits.

pub mod clipboard;
pub mod dir_walk;
pub mod ipc;
pub mod mmap;
pub mod ocr;
pub mod usn;
pub(crate) mod volumes;

pub use clipboard::WindowsClipboard;
pub use dir_walk::{WinDirEntry, read_dir_entries};
pub use mmap::ReadOnlyFileMapping;

use std::collections::HashSet;
use std::ffi::{OsString, c_void};
use std::fs;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr;
use std::slice;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

#[cfg(test)]
use nianova_ext_sdk::FileCategory;
use nianova_ext_sdk::{FileEntry, NianovaError, Result};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT,
    DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, POINT, RECT, RPC_E_CHANGED_MODE, S_FALSE, S_OK, SIZE,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, GetMonitorInfoW, GetObjectW, HBITMAP, HDC,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow, RGBQUAD,
};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, MoveFileExW};
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, CreateMutexW, GetCurrentProcess, GetCurrentThreadId,
    SetProcessWorkingSetSize,
};
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
    DRIVE_UNKNOWN,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{
    ExtractIconExW, FO_DELETE, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING, FOLDERID_Desktop,
    FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_ProgramData,
    ILCreateFromPathW, ILFree, SHCreateItemFromParsingName, SHFILEINFOW, SHFILEOPSTRUCTW,
    SHFileOperationW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW, SHGetKnownFolderPath,
    SHOpenFolderAndSelectItems, SIIGBF, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT,
    SIIGBF_THUMBNAILONLY, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GWL_EXSTYLE, GetClientRect, GetCursorPos, GetForegroundWindow, GetIconInfo,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HICON,
    HWND_TOPMOST, ICON_BIG, ICON_SMALL, ICONINFO, IMAGE_ICON, IsWindowVisible, LR_DEFAULTCOLOR,
    LR_SHARED, LoadImageW, PrivateExtractIconsW, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
    SPI_GETWORKAREA, SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, SystemParametersInfoW,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_SETICON, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows_sys::core::{GUID, HRESULT};

use crate::traits::{
    AppDirsBackend, FileOpsBackend, InstalledBrowser, PlatformWindowShim, ShellLaunchSpec,
    SingleInstanceGuard, ThumbnailProvider, WindowCornerStyle, validate_new_file_name,
};
use crate::types::PhysRect;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// Minimum interval between successful working-set trims to avoid high-frequency churn.
const MIN_WORKING_SET_TRIM_INTERVAL: Duration = Duration::from_secs(5);

static WORKING_SET_TRIM_LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn working_set_trim_throttle() -> &'static Mutex<Option<Instant>> {
    WORKING_SET_TRIM_LAST.get_or_init(|| Mutex::new(None))
}

/// Trims this process's working set via `SetProcessWorkingSetSize` with a 5-second cooldown.
pub fn trim_current_process_working_set() -> bool {
    trim_current_process_working_set_with_cooldown(MIN_WORKING_SET_TRIM_INTERVAL)
}

/// Trims this process's working set when `cooldown` has elapsed since the last successful trim.
///
/// Concurrent callers are serialized so only one trim can execute per cooldown window.
pub fn trim_current_process_working_set_with_cooldown(cooldown: Duration) -> bool {
    let mut last = working_set_trim_throttle()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if last.is_some_and(|when| when.elapsed() < cooldown) {
        return false;
    }
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle to the current process, and
    // `usize::MAX` (`SIZE_T` -1) for both bounds requests trimming to the minimum working set.
    let ok = unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) != 0 };
    if ok {
        *last = Some(Instant::now());
    }
    ok
}

/// Resets the shared working-set trim throttle timestamp (intended for tests).
#[doc(hidden)]
pub fn reset_working_set_trim_throttle() {
    *working_set_trim_throttle()
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
}

/// Lowers the calling thread's priority for background indexing/scanning work.
///
/// When `low_io` is true, tries `THREAD_MODE_BACKGROUND_BEGIN` (reduces both CPU and I/O
/// priority) and falls back to `THREAD_PRIORITY_BELOW_NORMAL` if unsupported. When
/// `low_io` is false, sets `THREAD_PRIORITY_BELOW_NORMAL`. Returns `true` if any setting succeeded.
pub fn set_current_thread_background_priority(low_io: bool) -> bool {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: `GetCurrentThread` returns a valid pseudo-handle for the calling thread.
    unsafe {
        if low_io && SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) != 0 {
            return true;
        }
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) != 0
    }
}

mod app_discovery;
pub(crate) mod capture;
mod capture_border;
mod capture_color;
mod shell_apps;
mod window_regions;

pub use capture_border::NativeCaptureBorder;

fn as_hwnd(hwnd: isize) -> *mut c_void {
    hwnd as *mut c_void
}

pub(crate) fn dwm_corner_preference(style: WindowCornerStyle) -> DWM_WINDOW_CORNER_PREFERENCE {
    match style {
        WindowCornerStyle::Default => DWMWCP_DEFAULT,
        WindowCornerStyle::Round => DWMWCP_ROUND,
        WindowCornerStyle::RoundSmall => DWMWCP_ROUNDSMALL,
        WindowCornerStyle::DoNotRound => DWMWCP_DONOTROUND,
    }
}

pub(crate) fn to_wide_null(s: &str) -> Result<Vec<u16>> {
    if s.contains('\0') {
        return Err(NianovaError::InvalidInput(format!(
            "string contains embedded NUL: {s:?}"
        )));
    }
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

/// RAII guard for an exclusively owned Win32 kernel object `HANDLE`.
pub(crate) struct OwnedHandle(HANDLE);

// SAFETY: Win32 kernel handles for pipes, volumes, and process tokens are
// safe to move across threads when uniquely owned; dropping closes the handle once.
unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    pub(crate) fn from_raw(raw: HANDLE) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(raw))
        }
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `OwnedHandle` exclusively owns a valid non-null, non-INVALID_HANDLE_VALUE handle.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn path_to_wide_null(path: &Path) -> Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(NianovaError::InvalidInput(format!(
            "path contains embedded NUL: {}",
            path.display()
        )));
    }
    wide.push(0);
    Ok(wide)
}

fn known_folder(folder: &windows_sys::core::GUID) -> Option<PathBuf> {
    let mut path_ptr: windows_sys::core::PWSTR = ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(folder, 0, ptr::null_mut(), &mut path_ptr) };
    if path_ptr.is_null() {
        return None;
    }
    let result = if hr == 0 {
        let mut len = 0usize;
        // SAFETY: SHGetKnownFolderPath guarantees a NUL-terminated UTF-16 buffer on S_OK.
        unsafe {
            while *path_ptr.add(len) != 0 {
                len += 1;
            }
            let wide = slice::from_raw_parts(path_ptr, len);
            Some(PathBuf::from(OsString::from_wide(wide)))
        }
    } else {
        None
    };
    unsafe {
        CoTaskMemFree(path_ptr.cast());
    }
    result
}

/// Windows implementation of [`AppDirsBackend`].
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsAppDirs;

impl AppDirsBackend for WindowsAppDirs {
    fn user_data_base_dir(&self) -> Option<PathBuf> {
        known_folder(&FOLDERID_LocalAppData).or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
    }

    fn machine_data_base_dir(&self) -> Option<PathBuf> {
        known_folder(&FOLDERID_ProgramData).or_else(|| {
            std::env::var_os("ProgramData")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
    }

    fn default_index_roots(&self) -> Vec<PathBuf> {
        dedup_existing_dirs([
            known_folder(&FOLDERID_Desktop),
            known_folder(&FOLDERID_Documents),
            known_folder(&FOLDERID_Downloads),
        ])
    }
    fn default_search_locations(&self) -> crate::DefaultSearchLocations {
        use windows_sys::Win32::UI::Shell::{
            FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads,
            FOLDERID_LocalAppData, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Profile,
            FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_Programs, FOLDERID_Videos,
        };
        let local = |candidates| {
            dedup_existing_dirs(candidates)
                .into_iter()
                .filter(|path| {
                    matches!(path.components().next(), Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
                })
                .collect()
        };
        let system_dir = windows_system_directory();
        let system_root = system_dir
            .as_deref()
            .and_then(path_drive_root)
            .or_else(|| Some(PathBuf::from(r"C:\")));

        let mut fixed_ntfs_drives: Vec<PathBuf> = Vec::new();
        let mut fixed_data_drives: Vec<PathBuf> = Vec::new();
        for volume in self::volumes::volumes().unwrap_or_default() {
            if volume.is_removable {
                continue;
            }
            for mount in &volume.mount_paths {
                let Some(root) = path_drive_root(mount) else {
                    continue;
                };
                let Ok(wide) = path_to_wide_null(&root) else {
                    continue;
                };
                // SAFETY: `wide` is a NUL-terminated drive root path.
                let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
                if drive_type != DRIVE_FIXED {
                    continue;
                }
                if volume.fs_name.eq_ignore_ascii_case("NTFS") {
                    push_unique_path(&mut fixed_ntfs_drives, root.clone());
                }
                let is_system_root = system_root.as_ref().is_some_and(|sys| {
                    sys.to_string_lossy()
                        .eq_ignore_ascii_case(&root.to_string_lossy())
                });
                let is_c_root = root.to_string_lossy().eq_ignore_ascii_case(r"C:\");
                if !is_system_root && !is_c_root {
                    push_unique_path(&mut fixed_data_drives, root);
                }
            }
        }

        crate::DefaultSearchLocations {
            user_roots: local(
                [
                    FOLDERID_Desktop,
                    FOLDERID_Documents,
                    FOLDERID_Downloads,
                    FOLDERID_Pictures,
                    FOLDERID_Videos,
                    FOLDERID_Music,
                ]
                .map(|folder| known_folder(&folder))
                .into_iter()
                .collect::<Vec<_>>(),
            ),
            start_menu: local(
                [FOLDERID_Programs, FOLDERID_CommonPrograms]
                    .map(|folder| known_folder(&folder))
                    .into(),
            ),
            install_roots: local(vec![
                known_folder(&FOLDERID_LocalAppData).map(|p| p.join("Programs")),
                known_folder(&FOLDERID_ProgramFiles),
                known_folder(&FOLDERID_ProgramFilesX86),
            ]),
            system_dir,
            user_profile: known_folder(&FOLDERID_Profile),
            fixed_ntfs_drives,
            fixed_data_drives,
        }
    }
}

/// Extracts `C:\` from a drive-letter root path like `C:\` (ignores folder mount points).
fn path_drive_root(path: &Path) -> Option<PathBuf> {
    let mut comps = path.components();
    let Some(Component::Prefix(prefix)) = comps.next() else {
        return None;
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return None;
    };
    if !matches!(comps.next(), Some(Component::RootDir)) || comps.next().is_some() {
        return None;
    }
    Some(PathBuf::from(format!("{}:\\", letter as char)))
}

fn push_unique_path(list: &mut Vec<PathBuf>, candidate: PathBuf) {
    let text = candidate.to_string_lossy();
    if !list
        .iter()
        .any(|existing| existing.to_string_lossy().eq_ignore_ascii_case(&text))
    {
        list.push(candidate);
    }
}

fn windows_system_directory() -> Option<PathBuf> {
    let mut buf = [0u16; 32768];
    // SAFETY: the API writes at most the given number of UTF-16 code units.
    let len = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    (len > 0 && len < buf.len()).then(|| PathBuf::from(OsString::from_wide(&buf[..len])))
}

fn validate_http_url(url: &str) -> Result<&str> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let scheme_len = if lower.starts_with("http://") {
        7
    } else if lower.starts_with("https://") {
        8
    } else {
        return Err(NianovaError::InvalidInput(
            "only http:// or https:// URLs are allowed".into(),
        ));
    };
    if trimmed.chars().any(|c| c.is_control())
        || trimmed[scheme_len..].trim().is_empty()
        || trimmed[scheme_len..].starts_with('/')
    {
        return Err(NianovaError::InvalidInput(
            "invalid http(s) URL target".into(),
        ));
    }
    Ok(trimmed)
}

struct BrowserRegKey(windows_sys::Win32::System::Registry::HKEY);

impl Drop for BrowserRegKey {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Registry::RegCloseKey(self.0);
        }
    }
}

fn open_browser_reg_key(
    parent: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
    access: u32,
) -> Option<BrowserRegKey> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::RegOpenKeyExW;
    let wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut handle = ptr::null_mut();
    let status = unsafe { RegOpenKeyExW(parent, wide.as_ptr(), 0, access, &mut handle) };
    (status == ERROR_SUCCESS).then(|| BrowserRegKey(handle))
}

fn read_reg_default_string(key: windows_sys::Win32::System::Registry::HKEY) -> Option<String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW};
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut bytes: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            key,
            ptr::null(),
            ptr::null(),
            flags,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS || !(2..=65_536).contains(&bytes) || bytes % 2 != 0 {
        return None;
    }
    let mut buf = vec![0u16; bytes as usize / 2];
    let status = unsafe {
        RegGetValueW(
            key,
            ptr::null(),
            ptr::null(),
            flags,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let end = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    let value = OsString::from_wide(&buf[..end])
        .to_string_lossy()
        .into_owned();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn expand_env_path(path: &Path) -> PathBuf {
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    let raw = path.as_os_str().to_string_lossy();
    if !raw.contains('%') {
        return path.to_path_buf();
    }
    let Ok(wide) = to_wide_null(&raw) else {
        return path.to_path_buf();
    };
    let needed = unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), ptr::null_mut(), 0) } as usize;
    if !(1..=32_768).contains(&needed) {
        return path.to_path_buf();
    }
    let mut buf = vec![0u16; needed];
    let written =
        unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), buf.as_mut_ptr(), needed as u32) }
            as usize;
    if written == 0 || written > needed {
        return path.to_path_buf();
    }
    PathBuf::from(OsString::from_wide(&buf[..written.saturating_sub(1)]))
}

fn extract_browser_exe_from_command(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        &rest[..end]
    } else if let Some(idx) = trimmed.to_ascii_lowercase().find(".exe") {
        &trimmed[..idx + 4]
    } else {
        return None;
    };
    if raw.trim().is_empty() {
        return None;
    }
    Some(expand_env_path(Path::new(raw.trim())))
}

fn browser_subkeys(key: windows_sys::Win32::System::Registry::HKEY) -> Vec<String> {
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::RegEnumKeyExW;
    let mut names = Vec::new();
    for index in 0..1024u32 {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                key,
                index,
                buf.as_mut_ptr(),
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
        if status == ERROR_MORE_DATA {
            continue;
        }
        if status != ERROR_SUCCESS {
            break;
        }
        let name = OsString::from_wide(&buf[..len as usize])
            .to_string_lossy()
            .into_owned();
        if !name.trim().is_empty() {
            names.push(name);
        }
    }
    names
}

fn discover_browsers_from_registry() -> Vec<InstalledBrowser> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    };

    let base = r"SOFTWARE\Clients\StartMenuInternet";
    let mut result = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut seen_ids = HashSet::new();

    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            let access = KEY_READ | view;
            let Some(root_key) = open_browser_reg_key(hive, base, access) else {
                continue;
            };
            for subkey_name in browser_subkeys(root_key.0) {
                let client_key = open_browser_reg_key(root_key.0, &subkey_name, access);
                let Some(client_key) = client_key else {
                    continue;
                };
                let display_name =
                    read_reg_default_string(client_key.0).unwrap_or_else(|| subkey_name.clone());
                let Some(cmd_key) =
                    open_browser_reg_key(client_key.0, r"shell\open\command", access)
                else {
                    continue;
                };
                let Some(command) = read_reg_default_string(cmd_key.0) else {
                    continue;
                };
                let Some(exe_path) = extract_browser_exe_from_command(&command) else {
                    continue;
                };
                if !exe_path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                    || !exe_path.is_file()
                {
                    continue;
                }
                let norm = crate::volumes::normal_drive_path(&exe_path)
                    .to_string_lossy()
                    .replace('/', "\\")
                    .to_lowercase();
                if !seen_paths.insert(norm) {
                    continue;
                }
                let id = if seen_ids.insert(subkey_name.to_lowercase()) {
                    subkey_name
                } else {
                    format!("{subkey_name}#{}", result.len())
                };
                result.push(InstalledBrowser {
                    id,
                    name: display_name,
                    executable: exe_path,
                });
            }
        }
    }
    result.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    result
}

fn dedup_existing_dirs(candidates: impl IntoIterator<Item = Option<PathBuf>>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut roots = Vec::new();
    for dir in candidates.into_iter().flatten() {
        if dir.is_dir() && seen.insert(normalize_data_root(&dir)) {
            roots.push(dir);
        }
    }
    roots
}

fn bring_to_top_no_resize(hwnd: isize) {
    unsafe {
        let _ = SetWindowPos(
            as_hwnd(hwnd),
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

fn monitor_work_and_dpi(monitor: *mut c_void) -> (PhysRect, u32) {
    if monitor.is_null() {
        return (WindowsWindowShim::primary_work_area(), 96);
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        rcMonitor: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rcWork: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dwFlags: 0,
    };
    let work = if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        let r = info.rcWork;
        PhysRect {
            x: r.left,
            y: r.top,
            w: r.right - r.left,
            h: r.bottom - r.top,
        }
    } else {
        WindowsWindowShim::primary_work_area()
    };
    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    let dpi = if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
        == 0
        && dpi_x > 0
    {
        dpi_x
    } else {
        96
    };
    (work, dpi)
}

/// Windows implementation of [`PlatformWindowShim`].
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsWindowShim;

fn window_client_rect_phys(hwnd: isize) -> Option<PhysRect> {
    let mut size = RECT::default();
    let mut origin = POINT::default();
    let handle = as_hwnd(hwnd);
    // Both outputs are initialized by Win32 only while the native handle is valid.
    if unsafe { GetClientRect(handle, &mut size) == 0 || ClientToScreen(handle, &mut origin) == 0 }
    {
        return None;
    }
    Some(PhysRect {
        x: origin.x,
        y: origin.y,
        w: size.right,
        h: size.bottom,
    })
}

fn outer_for_client(desired: PhysRect, outer: PhysRect, client: PhysRect) -> Option<PhysRect> {
    let adjust = |target: i32, exterior: i32, interior: i32| {
        i32::try_from(i64::from(target) + i64::from(exterior) - i64::from(interior)).ok()
    };
    let result = PhysRect {
        x: adjust(desired.x, outer.x, client.x)?,
        y: adjust(desired.y, outer.y, client.y)?,
        w: adjust(desired.w, outer.w, client.w)?,
        h: adjust(desired.h, outer.h, client.h)?,
    };
    (result.w > 0 && result.h > 0).then_some(result)
}

impl PlatformWindowShim for WindowsWindowShim {
    fn get_client_rect_phys(hwnd: isize) -> Option<PhysRect> {
        window_client_rect_phys(hwnd)
    }

    fn last_window_error() -> u32 {
        unsafe { GetLastError() }
    }

    fn window_capture_exclusion(hwnd: isize) -> std::result::Result<bool, u32> {
        use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowDisplayAffinity;
        windows::core::link!("ntdll.dll" "system" fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> i32);

        let mut affinity = 0;
        if unsafe { GetWindowDisplayAffinity(as_hwnd(hwnd), &mut affinity) } == 0 {
            return Err(unsafe { GetLastError() });
        }
        if affinity != WDA_EXCLUDEFROMCAPTURE {
            return Ok(false);
        }
        // Older Windows builds only mask the window like WDA_MONITOR.
        static FULL_EXCLUSION: OnceLock<std::result::Result<bool, u32>> = OnceLock::new();
        *FULL_EXCLUSION.get_or_init(|| {
            let mut info = OSVERSIONINFOW {
                dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
                ..Default::default()
            };
            let status = unsafe { RtlGetVersion(&mut info) };
            if status < 0 {
                return Err(status as u32);
            }
            Ok(info.dwBuildNumber >= 19041)
        })
    }

    fn extract_hwnd(window: &impl HasWindowHandle) -> Option<isize> {
        let handle = window.window_handle().ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        }
    }

    fn read_ex_style_flags(hwnd: isize) -> (bool, bool) {
        let style = unsafe { GetWindowLongPtrW(as_hwnd(hwnd), GWL_EXSTYLE) } as u32;
        let topmost = (style & WS_EX_TOPMOST) != 0;
        let toolwindow = (style & WS_EX_TOOLWINDOW) != 0;
        (topmost, toolwindow)
    }

    fn set_window_bounds_phys(hwnd: isize, rect: PhysRect, ensure_topmost: bool) -> bool {
        let insert_after = if ensure_topmost {
            HWND_TOPMOST
        } else {
            ptr::null_mut()
        };
        let flags =
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | if ensure_topmost { 0 } else { SWP_NOZORDER };
        let ok = unsafe {
            SetWindowPos(
                as_hwnd(hwnd),
                insert_after,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                flags,
            )
        };
        ok != 0
    }

    fn set_window_bounds_phys_exact(hwnd: isize, rect: PhysRect, ensure_topmost: bool) -> bool {
        if rect.w <= 0 || rect.h <= 0 {
            return false;
        }
        // Moving across monitors with different DPIs synchronously delivers WM_DPICHANGED,
        // during which GPUI applies Windows' scaled suggested_rect. Re-apply after the monitor
        // DPI settles so the window always reaches exact physical dimensions.
        for _ in 0..4 {
            if !Self::set_window_bounds_phys(hwnd, rect, ensure_topmost) {
                return false;
            }
            if let Some(actual) = Self::get_window_rect_phys(hwnd)
                && actual.x.abs_diff(rect.x) <= 1
                && actual.y.abs_diff(rect.y) <= 1
                && actual.w.abs_diff(rect.w) <= 1
                && actual.h.abs_diff(rect.h) <= 1
            {
                return true;
            }
        }
        Self::get_window_rect_phys(hwnd).is_some_and(|actual| {
            actual.x.abs_diff(rect.x) <= 1
                && actual.y.abs_diff(rect.y) <= 1
                && actual.w.abs_diff(rect.w) <= 1
                && actual.h.abs_diff(rect.h) <= 1
        })
    }

    fn get_window_rect_phys(hwnd: isize) -> Option<PhysRect> {
        let mut r = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(as_hwnd(hwnd), &mut r) } == 0 {
            return None;
        }
        Some(PhysRect {
            x: r.left,
            y: r.top,
            w: r.right - r.left,
            h: r.bottom - r.top,
        })
    }

    fn set_client_bounds_phys(hwnd: isize, desired: PhysRect, dpi: u32) -> bool {
        if desired.w <= 0 || desired.h <= 0 || dpi == 0 {
            return false;
        }
        // A move to another monitor may synchronously deliver WM_DPICHANGED.
        // Measure again after GPUI applies the suggested size and new margins.
        for _ in 0..4 {
            let Some(client) = window_client_rect_phys(hwnd) else {
                return false;
            };
            if client == desired && Self::dpi_for_window(hwnd) == dpi {
                return true;
            }
            let Some(outer) = Self::get_window_rect_phys(hwnd)
                .and_then(|outer| outer_for_client(desired, outer, client))
            else {
                return false;
            };
            if !Self::set_window_bounds_phys(hwnd, outer, false) {
                return false;
            }
        }
        window_client_rect_phys(hwnd).is_some_and(|client| {
            client.x.abs_diff(desired.x) <= 1
                && client.y.abs_diff(desired.y) <= 1
                && client.w.abs_diff(desired.w) <= 1
                && client.h.abs_diff(desired.h) <= 1
        })
    }

    /// Shows and focuses a utility window without injecting a synthetic `VK_MENU` keystroke.
    fn force_foreground(hwnd: isize) -> bool {
        let target = as_hwnd(hwnd);
        unsafe {
            ShowWindow(target, SW_SHOW);
            bring_to_top_no_resize(hwnd);

            if SetForegroundWindow(target) != 0 {
                SetFocus(target);
                return true;
            }

            let fg = GetForegroundWindow();
            if !fg.is_null() && fg != target {
                let fg_tid = GetWindowThreadProcessId(fg, ptr::null_mut());
                let my_tid = GetCurrentThreadId();
                if fg_tid != 0 && fg_tid != my_tid && AttachThreadInput(my_tid, fg_tid, 1) != 0 {
                    let ok = SetForegroundWindow(target) != 0;
                    SetFocus(target);
                    AttachThreadInput(my_tid, fg_tid, 0);
                    return ok;
                }
            }
            SetFocus(target);
            GetForegroundWindow() == target
        }
    }

    fn hide_window(hwnd: isize) {
        unsafe {
            ShowWindow(as_hwnd(hwnd), SW_HIDE);
        }
    }

    fn is_window_visible(hwnd: isize) -> bool {
        // SAFETY: IsWindowVisible validates the supplied handle.
        unsafe { IsWindowVisible(as_hwnd(hwnd)) != 0 }
    }

    fn show_window_without_activation(hwnd: isize) -> bool {
        // SAFETY: SetWindowPos validates the handle and ignores the insertion handle with NOZORDER.
        let shown = unsafe {
            SetWindowPos(
                as_hwnd(hwnd),
                ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW
                    | SWP_NOACTIVATE
                    | SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOOWNERZORDER,
            ) != 0
        };
        shown && Self::is_window_visible(hwnd)
    }

    fn set_window_excluded_from_capture(hwnd: isize, excluded: bool) -> bool {
        let affinity = if excluded {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        // SAFETY: SetWindowDisplayAffinity validates hwnd and only succeeds for top-level windows
        // belonging to the current process; returns 0 on unsupported OS builds (< Win10 2004).
        unsafe { SetWindowDisplayAffinity(as_hwnd(hwnd), affinity) != 0 }
    }

    fn set_window_click_through(hwnd: isize, click_through: bool) -> bool {
        use windows_sys::Win32::Foundation::SetLastError;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongPtrW, WS_EX_LAYERED,
            WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT,
        };

        let hwnd = as_hwnd(hwnd);
        let mask = (WS_EX_LAYERED | WS_EX_TRANSPARENT) as isize;
        // SAFETY: Both calls validate the HWND. Reset last error to distinguish
        // a successful zero previous value from failure.
        unsafe {
            SetLastError(0);
            let old = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if old == 0 && GetLastError() != 0 {
                return false;
            }
            let new = if click_through {
                old | mask
            } else {
                old & !mask
            };
            SetLastError(0);
            if SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new) == 0 && GetLastError() != 0 {
                return false;
            }
            // Initialize opacity for traditional layered windows. DirectComposition
            // windows with WS_EX_NOREDIRECTIONBITMAP reject this call.
            if click_through
                && old & WS_EX_LAYERED as isize == 0
                && old & WS_EX_NOREDIRECTIONBITMAP as isize == 0
                && SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) == 0
            {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, old);
                return false;
            }
            true
        }
    }

    fn set_window_corner_style(hwnd: isize, style: WindowCornerStyle) -> bool {
        if hwnd == 0 {
            return false;
        }
        let pref = dwm_corner_preference(style);
        // SAFETY: `pref` is a valid `DWM_WINDOW_CORNER_PREFERENCE` value and DWM reads
        // `cbattribute` bytes from `pvattribute` synchronously. Windows 10 rejects attribute 33
        // with `E_INVALIDARG`, which surfaces as `Err` and returns `false` for graceful fallback.
        unsafe {
            DwmSetWindowAttribute(
                HWND(hwnd as *mut _),
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &pref as *const _ as *const _,
                size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            )
            .is_ok()
        }
    }

    fn dpi_for_window(hwnd: isize) -> u32 {
        let dpi = unsafe { GetDpiForWindow(as_hwnd(hwnd)) };
        if dpi == 0 { 96 } else { dpi }
    }

    fn monitor_work_area_and_dpi_for_hwnd(hwnd: isize) -> (PhysRect, u32) {
        let monitor = unsafe { MonitorFromWindow(as_hwnd(hwnd), MONITOR_DEFAULTTONEAREST) };
        monitor_work_and_dpi(monitor)
    }

    fn monitor_work_area_and_dpi_for_point(x: i32, y: i32) -> (PhysRect, u32) {
        let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        monitor_work_and_dpi(monitor)
    }

    fn monitor_work_area_and_dpi_for_cursor() -> (PhysRect, u32) {
        if let Some((x, y)) = Self::cursor_position_phys() {
            return Self::monitor_work_area_and_dpi_for_point(x, y);
        }
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() {
            return Self::monitor_work_area_and_dpi_for_hwnd(fg as isize);
        }
        Self::monitor_work_area_and_dpi_for_point(0, 0)
    }

    fn cursor_position_phys() -> Option<(i32, i32)> {
        let mut pt = POINT { x: 0, y: 0 };
        (unsafe { GetCursorPos(&mut pt) } != 0).then_some((pt.x, pt.y))
    }

    fn monitor_id_for_point(x: i32, y: i32) -> Option<u64> {
        let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        (!monitor.is_null()).then_some(monitor as usize as u64)
    }

    fn primary_work_area() -> PhysRect {
        let mut r = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        unsafe {
            let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut r as *mut RECT).cast(), 0);
        }
        PhysRect {
            x: r.left,
            y: r.top,
            w: r.right - r.left,
            h: r.bottom - r.top,
        }
    }

    fn working_set_mb() -> Option<f64> {
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            PageFaultCount: 0,
            PeakWorkingSetSize: 0,
            WorkingSetSize: 0,
            QuotaPeakPagedPoolUsage: 0,
            QuotaPagedPoolUsage: 0,
            QuotaPeakNonPagedPoolUsage: 0,
            QuotaNonPagedPoolUsage: 0,
            PagefileUsage: 0,
            PeakPagefileUsage: 0,
        };
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            )
        };
        if ok == 0 {
            return None;
        }
        Some(counters.WorkingSetSize as f64 / (1024.0 * 1024.0))
    }

    fn trim_working_set() -> bool {
        trim_current_process_working_set()
    }

    fn set_window_icon_from_exe(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        // SAFETY: `ptr::null()` queries the current executable module handle.
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
        if hinstance.is_null() {
            return;
        }
        let target = as_hwnd(hwnd);
        for (cx_metric, cy_metric, slot) in [
            (SM_CXSMICON, SM_CYSMICON, ICON_SMALL),
            (SM_CXICON, SM_CYICON, ICON_BIG),
        ] {
            // SAFETY: Standard Win32 icon metric lookup and shared resource load (`ID = 1`).
            // Because `LR_SHARED` is set, the returned handle must not be passed to `DestroyIcon`.
            unsafe {
                let cx = GetSystemMetrics(cx_metric);
                let cy = GetSystemMetrics(cy_metric);
                let icon = LoadImageW(
                    hinstance,
                    ptr::without_provenance::<u16>(1),
                    IMAGE_ICON,
                    cx,
                    cy,
                    LR_SHARED | LR_DEFAULTCOLOR,
                );
                if !icon.is_null() {
                    SendMessageW(target, WM_SETICON, slot as usize, icon as isize);
                }
            }
        }
    }
}

/// Windows implementation of [`FileOpsBackend`].
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsFileOps;

impl FileOpsBackend for WindowsFileOps {
    fn open_path(&self, path: &Path) -> Result<()> {
        let op = to_wide_null("open")?;
        let file = path_to_wide_null(path)?;
        let ret = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if ret <= 32 {
            return Err(NianovaError::Platform(format!(
                "ShellExecuteW failed for {} with code {ret}",
                path.display()
            )));
        }
        Ok(())
    }

    fn open_path_as_admin(&self, path: &Path) -> Result<()> {
        let verb = to_wide_null("runas")?;
        let file = path_to_wide_null(path)?;
        let ret = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if ret <= 32 {
            return Err(NianovaError::Platform(format!(
                "ShellExecuteW runas failed for {} with code {ret}",
                path.display()
            )));
        }
        Ok(())
    }

    fn open_shell_target(&self, target: &ShellLaunchSpec) -> Result<()> {
        let file_str = target.target.trim();
        if file_str.is_empty() {
            return Err(NianovaError::InvalidInput(
                "shell target must not be empty".into(),
            ));
        }
        let verb = to_wide_null(if target.run_as_admin { "runas" } else { "open" })?;
        let file = to_wide_null(file_str)?;
        let params = target
            .args
            .as_deref()
            .map(str::trim)
            .filter(|args| !args.is_empty())
            .map(to_wide_null)
            .transpose()?;
        let params_ptr = params.as_ref().map_or(ptr::null(), |p| p.as_ptr());
        let ret = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                params_ptr,
                ptr::null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if ret <= 32 {
            return Err(NianovaError::Platform(format!(
                "ShellExecuteW failed for {} with code {ret}",
                file_str
            )));
        }
        Ok(())
    }

    fn discover_installed_browsers(&self) -> Vec<InstalledBrowser> {
        discover_browsers_from_registry()
    }

    fn open_url_with_browser(&self, url: &str, browser_exe: Option<&Path>) -> Result<()> {
        let trimmed = validate_http_url(url)?;
        match browser_exe {
            Some(exe) => {
                let is_exe = exe
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
                if !is_exe {
                    return Err(NianovaError::InvalidInput(format!(
                        "browser path must be an .exe file: {}",
                        exe.display()
                    )));
                }
                if !exe.is_file() {
                    return Err(NianovaError::Platform(format!(
                        "browser executable not found: {}",
                        exe.display()
                    )));
                }
                // Spawn the browser directly with `url` as a separate argument; never via `cmd /C`.
                std::process::Command::new(exe)
                    .arg(trimmed)
                    .spawn()
                    .map(|_| ())
                    .map_err(|err| {
                        NianovaError::Platform(format!(
                            "failed to launch browser {}: {err}",
                            exe.display()
                        ))
                    })
            }
            None => {
                let verb = to_wide_null("open")?;
                let file = to_wide_null(trimmed)?;
                let ret = unsafe {
                    ShellExecuteW(
                        ptr::null_mut(),
                        verb.as_ptr(),
                        file.as_ptr(),
                        ptr::null(),
                        ptr::null(),
                        SW_SHOWNORMAL,
                    )
                } as isize;
                if ret <= 32 {
                    return Err(NianovaError::Platform(format!(
                        "ShellExecuteW failed to open URL with code {ret}"
                    )));
                }
                Ok(())
            }
        }
    }

    fn system_tool_exists(&self, rel_name: &str) -> bool {
        let clean = rel_name.trim().replace('/', "\\");
        if clean.is_empty()
            || clean.starts_with('\\')
            || clean.contains(':')
            || clean.chars().any(|c| c == '\0')
            || clean.split('\\').any(|seg| seg.is_empty() || seg == "..")
        {
            return false;
        }
        let Some(system_dir) = windows_system_directory() else {
            return false;
        };
        if system_dir.join(&clean).is_file() {
            return true;
        }
        system_dir
            .parent()
            .is_some_and(|windows_dir| windows_dir.join(&clean).is_file())
    }

    fn reveal_in_explorer(&self, path: &Path) -> Result<()> {
        let _com = ComInitGuard::init_sta()?;
        let wide = path_to_wide_null(path)?;
        let pidl = PidlGuard(unsafe { ILCreateFromPathW(wide.as_ptr()) });
        if pidl.0.is_null() {
            return Err(NianovaError::Platform(format!(
                "ILCreateFromPathW failed for {}",
                path.display()
            )));
        }
        // Passing cidl = 0 with a fully qualified item PIDL opens the parent folder
        // and selects that item, handling commas, spaces, Unicode, and long paths.
        let hr = unsafe { SHOpenFolderAndSelectItems(pidl.0, 0, ptr::null(), 0) };
        if hr < 0 {
            return Err(NianovaError::Platform(format!(
                "SHOpenFolderAndSelectItems failed for {} with HRESULT {hr:#x}",
                path.display()
            )));
        }
        Ok(())
    }

    /// Moves `path` to the Windows Recycle Bin.
    ///
    /// Rejects relative paths, drive roots, and any volume where `GetDriveTypeW` does not
    /// return `DRIVE_FIXED` (such as removable, network, or optical drives), because the
    /// Windows shell permanently deletes items on those volumes instead of recycling them.
    /// Omits `FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI` and sets `FOF_WANTNUKEWARNING`
    /// so Windows never silently deletes permanently when the Recycle Bin is unavailable or full.
    fn move_to_trash(&self, path: &Path) -> Result<()> {
        let root = drive_root_for_path(path)?;
        let root_wide = to_wide_null(&root)?;
        let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
        if drive_type != DRIVE_FIXED {
            return Err(NianovaError::Platform(format!(
                "refusing to move {} to trash: volume {root} is {} (type {drive_type}), not a fixed drive",
                path.display(),
                drive_type_label(drive_type)
            )));
        }

        let mut from = path_to_wide_null(path)?;
        // SHFileOperationW requires a double-NUL terminated list of paths.
        from.push(0);

        let mut op = SHFILEOPSTRUCTW {
            hwnd: ptr::null_mut(),
            wFunc: FO_DELETE,
            pFrom: from.as_ptr(),
            pTo: ptr::null(),
            fFlags: (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING) as u16,
            fAnyOperationsAborted: 0,
            hNameMappings: ptr::null_mut(),
            lpszProgressTitle: ptr::null(),
        };

        let ret = unsafe { SHFileOperationW(&mut op) };
        if ret != 0 {
            return Err(NianovaError::Platform(format!(
                "SHFileOperationW failed for {} with code {ret:#x}",
                path.display()
            )));
        }
        if op.fAnyOperationsAborted != 0 {
            return Err(NianovaError::Platform(format!(
                "move to trash was aborted for {}",
                path.display()
            )));
        }
        Ok(())
    }

    fn rename_path(&self, path: &Path, new_name: &str) -> Result<PathBuf> {
        let valid = validate_new_file_name(new_name)?;
        let parent = path.parent().ok_or_else(|| {
            NianovaError::InvalidInput(format!("path has no parent directory: {}", path.display()))
        })?;
        let target = parent.join(valid);
        let src_w = path_to_wide_null(path)?;
        let dst_w = path_to_wide_null(&target)?;
        // Flags = 0 intentionally omits MOVEFILE_REPLACE_EXISTING so renaming onto an
        // existing file fails atomically instead of silently overwriting it.
        let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_ALREADY_EXISTS || err == ERROR_FILE_EXISTS {
                return Err(NianovaError::Conflict(format!(
                    "target already exists: {}",
                    target.display()
                )));
            }
            return Err(std::io::Error::from_raw_os_error(err as i32).into());
        }
        Ok(target)
    }

    fn discover_installed_apps(&self) -> Vec<FileEntry> {
        let locations = WindowsAppDirs.default_search_locations();
        self.discover_apps(&crate::AppDiscoveryOptions {
            start_menu: locations.start_menu,
            ..Default::default()
        })
        .into_iter()
        .filter_map(|app| app.file().cloned())
        .collect()
    }

    fn launch_shell_app(&self, aumid: &str) -> Result<()> {
        shell_apps::launch(aumid)
    }

    fn discover_apps(&self, options: &crate::AppDiscoveryOptions) -> Vec<crate::DiscoveredApp> {
        app_discovery::discover_files(options, Default::default(), &|_| true)
    }

    fn discover_apps_filtered(
        &self,
        options: &crate::AppDiscoveryOptions,
        permit: &dyn Fn(&crate::AppDiscoveryPath<'_>) -> bool,
    ) -> Vec<crate::DiscoveredApp> {
        crate::merge_app_discovery(&self.discover_app_batches(options, permit))
    }

    fn discover_app_batches(
        &self,
        options: &crate::AppDiscoveryOptions,
        permit: &dyn Fn(&crate::AppDiscoveryPath<'_>) -> bool,
    ) -> Vec<crate::AppDiscoveryBatch> {
        let registered = options
            .include_registered
            .then(app_discovery::registered_apps);
        let mut batches = app_discovery::discover_batches(options, registered, permit);
        if options.include_registered {
            batches.push(shell_apps::discover(permit));
        }
        batches
    }
}

/// Windows implementation of [`ThumbnailProvider`] using `IShellItemImageFactory`
/// with a bounded cross-platform `image` fallback for regular image files.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsThumbnailProvider;

const IID_ISHELL_ITEM_IMAGE_FACTORY: GUID = GUID {
    data1: 0xBCC1_8B79,
    data2: 0xBA16,
    data3: 0x442F,
    data4: [0x80, 0xC4, 0x8A, 0x59, 0xC3, 0x0C, 0x46, 0x3B],
};

const MAX_SHELL_BITMAP_DIM: u32 = 4096;
const MAX_ICON_PX: u32 = 128;

#[repr(C)]
struct IShellItemImageFactoryVtbl {
    query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv_object: *mut *mut c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    get_image: unsafe extern "system" fn(
        this: *mut c_void,
        size: SIZE,
        flags: SIIGBF,
        phbm: *mut HBITMAP,
    ) -> HRESULT,
}

#[repr(C)]
struct IShellItemImageFactoryRaw {
    vtbl: *const IShellItemImageFactoryVtbl,
}

struct ComObjectGuard(*mut c_void);

impl Drop for ComObjectGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `ComObjectGuard` owns a valid COM interface pointer whose vtable
            // begins with the standard `IUnknown` header.
            unsafe {
                let raw = self.0 as *const IShellItemImageFactoryRaw;
                ((*(*raw).vtbl).release)(self.0);
            }
        }
    }
}

struct HBitmapGuard(HBITMAP);

impl Drop for HBitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `HBitmapGuard` exclusively owns the `HBITMAP` returned by `GetImage` or `GetIconInfo`.
            unsafe {
                DeleteObject(self.0);
            }
        }
    }
}

struct HIconGuard(HICON);

impl Drop for HIconGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `HIconGuard` exclusively owns the `HICON` returned by `SHGetFileInfoW`.
            unsafe {
                DestroyIcon(self.0);
            }
        }
    }
}

struct MemoryDcGuard(HDC);

impl Drop for MemoryDcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `MemoryDcGuard` exclusively owns the DC created by `CreateCompatibleDC`.
            unsafe {
                DeleteDC(self.0);
            }
        }
    }
}

fn shell_parsing_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut s = abs.to_string_lossy().replace('/', "\\");
    if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
        s = format!("\\\\{rest}");
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        s = rest.to_string();
    }
    PathBuf::from(s)
}

fn read_bitmap_dimensions(hbmp: HBITMAP) -> Option<(u32, u32)> {
    let mut bm = BITMAP {
        bmType: 0,
        bmWidth: 0,
        bmHeight: 0,
        bmWidthBytes: 0,
        bmPlanes: 0,
        bmBitsPixel: 0,
        bmBits: ptr::null_mut(),
    };
    // SAFETY: `hbmp` is valid and `bm` has size `size_of::<BITMAP>()`.
    let got_obj = unsafe {
        GetObjectW(
            hbmp,
            size_of::<BITMAP>() as i32,
            (&mut bm as *mut BITMAP).cast(),
        )
    };
    if got_obj == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        return None;
    }
    Some((bm.bmWidth as u32, bm.bmHeight as u32))
}

fn read_bgra_dib(dc: HDC, hbmp: HBITMAP, width: u32, height: u32) -> Option<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative height requests a top-down DIB starting at row 0.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    };

    let byte_len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let mut pixels = vec![0u8; byte_len];

    // SAFETY: `pixels` holds `width * height * 4` bytes matching the 32bpp top-down `bmi`.
    let lines = unsafe {
        GetDIBits(
            dc,
            hbmp,
            0,
            height,
            pixels.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines != height as i32 {
        return None;
    }
    Some(pixels)
}

#[repr(C)]
struct BitmapInfo1Bpp {
    header: BITMAPINFOHEADER,
    colors: [RGBQUAD; 2],
}

fn apply_icon_mask_alpha(
    dc: HDC,
    hbm_mask: HBITMAP,
    width: u32,
    height: u32,
    pixels: &mut [u8],
) -> bool {
    let Some((mask_w, mask_h)) = read_bitmap_dimensions(hbm_mask) else {
        return false;
    };
    if mask_w != width || mask_h < height || mask_h > MAX_SHELL_BITMAP_DIM * 2 {
        return false;
    }
    let row_stride = (width as usize).div_ceil(32) * 4;
    let Some(mask_len) = row_stride.checked_mul(mask_h as usize) else {
        return false;
    };
    let mut mask_bits = vec![0u8; mask_len];
    let zero_quad = RGBQUAD {
        rgbBlue: 0,
        rgbGreen: 0,
        rgbRed: 0,
        rgbReserved: 0,
    };
    let mut bmi = BitmapInfo1Bpp {
        header: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(mask_h as i32),
            biPlanes: 1,
            biBitCount: 1,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        colors: [zero_quad, zero_quad],
    };
    // SAFETY: `bmi` includes a 2-entry `RGBQUAD` table required for 1bpp `GetDIBits`,
    // and `mask_bits` holds `row_stride * mask_h` bytes for the top-down DIB.
    let lines = unsafe {
        GetDIBits(
            dc,
            hbm_mask,
            0,
            mask_h,
            mask_bits.as_mut_ptr().cast(),
            (&mut bmi as *mut BitmapInfo1Bpp).cast(),
            DIB_RGB_COLORS,
        )
    };
    if lines != mask_h as i32 {
        return false;
    }

    apply_mask_bits(width, height, pixels, &mask_bits, row_stride);
    true
}

fn apply_mask_bits(
    width: u32,
    height: u32,
    pixels: &mut [u8],
    mask_bits: &[u8],
    row_stride: usize,
) {
    for y in 0..height as usize {
        let mask_row = &mask_bits[y * row_stride..(y + 1) * row_stride];
        let pixel_row_offset = y * width as usize * 4;
        for x in 0..width as usize {
            let transparent = (mask_row[x >> 3] & (0x80 >> (x & 7))) != 0;
            pixels[pixel_row_offset + x * 4 + 3] = if transparent { 0 } else { 255 };
        }
    }
}

fn encode_bgra_png(
    width: u32,
    height: u32,
    mut pixels: Vec<u8>,
    target_px: u32,
    preserve_all_zero_alpha: bool,
) -> Result<Option<Vec<u8>>> {
    if width == 0 || height == 0 || target_px == 0 {
        return Ok(None);
    }
    if preserve_all_zero_alpha && pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
    } else {
        crate::thumbnail::bgra_to_rgba_in_place(&mut pixels);
    }
    let Some(rgba) = image::RgbaImage::from_raw(width, height, pixels) else {
        return Ok(None);
    };

    let final_rgba = if width > target_px || height > target_px {
        let scale =
            (f64::from(target_px) / f64::from(width)).min(f64::from(target_px) / f64::from(height));
        let tw = ((f64::from(width) * scale).round() as u32).clamp(1, target_px);
        let th = ((f64::from(height) * scale).round() as u32).clamp(1, target_px);
        image::imageops::thumbnail(&rgba, tw, th)
    } else {
        rgba
    };

    crate::thumbnail::encode_rgba_png(&final_rgba).map(Some)
}

fn hbitmap_to_png(hbmp: HBITMAP, target_px: u32) -> Result<Option<Vec<u8>>> {
    let Some((width, height)) = read_bitmap_dimensions(hbmp) else {
        return Ok(None);
    };
    if width > MAX_SHELL_BITMAP_DIM || height > MAX_SHELL_BITMAP_DIM {
        return Ok(None);
    }
    let dc = MemoryDcGuard(unsafe { CreateCompatibleDC(ptr::null_mut()) });
    if dc.0.is_null() {
        return Ok(None);
    }
    let Some(pixels) = read_bgra_dib(dc.0, hbmp, width, height) else {
        return Ok(None);
    };
    if pixels.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    encode_bgra_png(width, height, pixels, target_px, false)
}

fn shell_item_image_png(wide: &[u16], target_px: u32, flags: SIIGBF) -> Result<Option<Vec<u8>>> {
    let mut factory_ptr: *mut c_void = ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated UTF-16 and `IID_ISHELL_ITEM_IMAGE_FACTORY` matches
    // `IShellItemImageFactoryRaw`.
    let hr = unsafe {
        SHCreateItemFromParsingName(
            wide.as_ptr(),
            ptr::null_mut(),
            &IID_ISHELL_ITEM_IMAGE_FACTORY,
            &mut factory_ptr,
        )
    };
    if hr < 0 || factory_ptr.is_null() {
        return Ok(None);
    }
    let factory = ComObjectGuard(factory_ptr);

    let mut hbmp_raw: HBITMAP = ptr::null_mut();
    let requested = SIZE {
        cx: target_px as i32,
        cy: target_px as i32,
    };
    // SAFETY: `factory.0` is a live `IShellItemImageFactory` pointer valid for this call.
    let hr = unsafe {
        let raw = factory.0 as *const IShellItemImageFactoryRaw;
        ((*(*raw).vtbl).get_image)(factory.0, requested, flags, &mut hbmp_raw)
    };
    if hr < 0 || hbmp_raw.is_null() {
        return Ok(None);
    }
    let hbmp = HBitmapGuard(hbmp_raw);
    hbitmap_to_png(hbmp.0, target_px)
}

fn shell_thumbnail_png(path: &Path, target_px: u32) -> Result<Option<Vec<u8>>> {
    let _com = ComInitGuard::init_sta()?;
    let wide = path_to_wide_null(&shell_parsing_path(path))?;
    shell_item_image_png(&wide, target_px, SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT)
}

fn decode_monochrome_icon_mask(
    width: u32,
    height: u32,
    mask_bits: &[u8],
    row_stride: usize,
) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    let mut rgba = vec![0u8; width * height * 4];
    for y in 0..height {
        let and_row = &mask_bits[y * row_stride..(y + 1) * row_stride];
        let xor_row = &mask_bits[(y + height) * row_stride..(y + height + 1) * row_stride];
        for x in 0..width {
            let bit = 0x80 >> (x & 7);
            let and_bit = (and_row[x >> 3] & bit) != 0;
            let xor_bit = (xor_row[x >> 3] & bit) != 0;
            let pixel = match (and_bit, xor_bit) {
                (true, false) => [0, 0, 0, 0],
                (false, false) => [0, 0, 0, 255],
                (false, true) | (true, true) => [255, 255, 255, 255],
            };
            let offset = (y * width + x) * 4;
            rgba[offset..offset + 4].copy_from_slice(&pixel);
        }
    }
    rgba
}

fn hicon_to_png(hicon: HICON, target_px: u32) -> Result<Option<Vec<u8>>> {
    let mut info = ICONINFO {
        fIcon: 0,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: ptr::null_mut(),
        hbmColor: ptr::null_mut(),
    };
    // SAFETY: `hicon` is a live icon handle owned by the caller for this call.
    if unsafe { GetIconInfo(hicon, &mut info) } == 0 {
        return Ok(None);
    }
    let hbm_color = HBitmapGuard(info.hbmColor);
    let hbm_mask = HBitmapGuard(info.hbmMask);

    if !hbm_color.0.is_null() {
        let Some((width, height)) = read_bitmap_dimensions(hbm_color.0) else {
            return Ok(None);
        };
        if width > MAX_SHELL_BITMAP_DIM || height > MAX_SHELL_BITMAP_DIM {
            return Ok(None);
        }
        let dc = MemoryDcGuard(unsafe { CreateCompatibleDC(ptr::null_mut()) });
        if dc.0.is_null() {
            return Ok(None);
        }
        let Some(mut pixels) = read_bgra_dib(dc.0, hbm_color.0, width, height) else {
            return Ok(None);
        };
        let all_alpha_zero = pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0);
        let mask_applied = if all_alpha_zero && !hbm_mask.0.is_null() {
            apply_icon_mask_alpha(dc.0, hbm_mask.0, width, height, &mut pixels)
        } else {
            false
        };
        return encode_bgra_png(width, height, pixels, target_px, mask_applied);
    }

    if hbm_color.0.is_null() && !hbm_mask.0.is_null() {
        let Some((mask_w, mask_h)) = read_bitmap_dimensions(hbm_mask.0) else {
            return Ok(None);
        };
        if !(1..=MAX_SHELL_BITMAP_DIM).contains(&mask_w)
            || !(2..=MAX_SHELL_BITMAP_DIM * 2).contains(&mask_h)
            || mask_h % 2 != 0
        {
            return Ok(None);
        }
        let row_stride = (mask_w as usize).div_ceil(32) * 4;
        let Some(mask_len) = row_stride.checked_mul(mask_h as usize) else {
            return Ok(None);
        };
        let mut mask_bits = vec![0u8; mask_len];
        let dc = MemoryDcGuard(unsafe { CreateCompatibleDC(ptr::null_mut()) });
        if dc.0.is_null() {
            return Ok(None);
        }
        let zero_quad = RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        };
        let mut bmi = BitmapInfo1Bpp {
            header: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: mask_w as i32,
                biHeight: -(mask_h as i32),
                biPlanes: 1,
                biBitCount: 1,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            colors: [zero_quad, zero_quad],
        };
        // SAFETY: `bmi` has the 2-entry color table required by 1bpp `GetDIBits` and
        // `mask_bits` has `row_stride * mask_h` bytes for the top-down DIB.
        let lines = unsafe {
            GetDIBits(
                dc.0,
                hbm_mask.0,
                0,
                mask_h,
                mask_bits.as_mut_ptr().cast(),
                (&mut bmi as *mut BitmapInfo1Bpp).cast(),
                DIB_RGB_COLORS,
            )
        };
        if lines != mask_h as i32 {
            return Ok(None);
        }
        let height = mask_h / 2;
        let rgba = decode_monochrome_icon_mask(mask_w, height, &mask_bits, row_stride);
        if rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
            return Ok(None);
        }
        let Some(rgba) = image::RgbaImage::from_raw(mask_w, height, rgba) else {
            return Ok(None);
        };
        if target_px == 0 {
            return Ok(None);
        }
        let final_rgba = if mask_w > target_px || height > target_px {
            let scale = (f64::from(target_px) / f64::from(mask_w))
                .min(f64::from(target_px) / f64::from(height));
            let tw = ((f64::from(mask_w) * scale).round() as u32).clamp(1, target_px);
            let th = ((f64::from(height) * scale).round() as u32).clamp(1, target_px);
            image::imageops::thumbnail(&rgba, tw, th)
        } else {
            rgba
        };
        return crate::thumbnail::encode_rgba_png(&final_rgba).map(Some);
    }

    Ok(None)
}

fn shgetfileinfo_icon_png(wide: &[u16], target_px: u32) -> Result<Option<Vec<u8>>> {
    let mut shfi = SHFILEINFOW {
        hIcon: ptr::null_mut(),
        iIcon: 0,
        dwAttributes: 0,
        szDisplayName: [0; 260],
        szTypeName: [0; 80],
    };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `shfi` matches `size_of::<SHFILEINFOW>()`.
    let ret = unsafe {
        SHGetFileInfoW(
            wide.as_ptr(),
            0,
            &mut shfi,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ret == 0 || shfi.hIcon.is_null() {
        return Ok(None);
    }
    let icon = HIconGuard(shfi.hIcon);
    hicon_to_png(icon.0, target_px)
}

fn extract_private_icon_png(
    path: &Path,
    icon_index: i32,
    target_px: u32,
) -> Result<Option<Vec<u8>>> {
    let wide = path_to_wide_null(path)?;
    let mut hicon: HICON = ptr::null_mut();
    let mut icon_id: u32 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `hicon`/`icon_id` are valid out-pointers.
    let extracted = unsafe {
        PrivateExtractIconsW(
            wide.as_ptr(),
            icon_index,
            target_px as i32,
            target_px as i32,
            &mut hicon,
            &mut icon_id,
            1,
            0,
        )
    };
    if extracted == 0 || hicon.is_null() {
        hicon = ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `hicon` is a valid out-pointer.
        unsafe {
            ExtractIconExW(wide.as_ptr(), icon_index, &mut hicon, ptr::null_mut(), 1);
        }
    }
    if hicon.is_null() {
        return Ok(None);
    }
    let icon = HIconGuard(hicon);
    hicon_to_png(icon.0, target_px)
}

fn shell_icon_png_inner(path: &Path, target_px: u32, depth: u8) -> Result<Option<Vec<u8>>> {
    let wide = path_to_wide_null(&shell_parsing_path(path))?;
    for flags in [
        SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT,
        SIIGBF_BIGGERSIZEOK | SIIGBF_RESIZETOFIT,
        SIIGBF_RESIZETOFIT,
    ] {
        if let Ok(Some(bytes)) = shell_item_image_png(&wide, target_px, flags) {
            return Ok(Some(bytes));
        }
    }

    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    if depth == 0 && extension.eq_ignore_ascii_case("lnk") {
        if let Some((icon_path, icon_index)) = shell_apps::shortcut_icon_location(path)
            && let Ok(Some(bytes)) = extract_private_icon_png(&icon_path, icon_index, target_px)
        {
            return Ok(Some(bytes));
        }
        if let Some((target, _args)) = shell_apps::shortcut_target(path)
            && let Ok(Some(bytes)) = shell_icon_png_inner(&target, target_px, 1)
        {
            return Ok(Some(bytes));
        }
    }

    if ["exe", "dll", "ico", "cpl", "scr"]
        .iter()
        .any(|ext| extension.eq_ignore_ascii_case(ext))
        && let Ok(Some(bytes)) = extract_private_icon_png(path, 0, target_px)
    {
        return Ok(Some(bytes));
    }

    shgetfileinfo_icon_png(&wide, target_px)
}

fn shell_icon_png(path: &Path, target_px: u32) -> Result<Option<Vec<u8>>> {
    let _com = ComInitGuard::init_sta()?;
    shell_icon_png_inner(path, target_px, 0)
}

impl ThumbnailProvider for WindowsThumbnailProvider {
    fn thumbnail_png(&self, path: &Path, size_px: u32) -> Result<Option<Vec<u8>>> {
        let Ok(meta) = fs::metadata(path) else {
            return Ok(None);
        };
        if !meta.is_file() {
            return Ok(None);
        }

        let target = crate::thumbnail::clamp_thumbnail_px(size_px);
        if let Ok(Some(bytes)) = shell_thumbnail_png(path, target) {
            return Ok(Some(bytes));
        }
        crate::thumbnail::fallback_thumbnail_png(path, target)
    }

    fn file_icon_png(&self, path: &Path, size_px: u32) -> Result<Option<Vec<u8>>> {
        if fs::symlink_metadata(path).is_err() && !path.exists() {
            return Ok(None);
        }
        let target = size_px.clamp(crate::thumbnail::MIN_THUMBNAIL_PX, MAX_ICON_PX);
        shell_icon_png(path, target)
    }

    fn shell_app_icon_png(&self, aumid: &str, size_px: u32) -> Result<Option<Vec<u8>>> {
        let trimmed = aumid.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Ok(None);
        }
        let target = size_px.clamp(crate::thumbnail::MIN_THUMBNAIL_PX, MAX_ICON_PX);
        shell_apps::icon_png(trimmed, target)
    }
}

/// Holds a named Windows mutex scoped to a normalized data root path.
pub(crate) struct WindowsSingleInstance {
    handle: isize,
}

impl Drop for WindowsSingleInstance {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                CloseHandle(self.handle as HANDLE);
            }
        }
    }
}

/// Returns the current process ID.
pub fn current_pid() -> u32 {
    std::process::id()
}

/// Waits for `pid` to exit up to `timeout`.
///
/// Returns `Ok(true)` if the process exited (or no longer exists), and `Ok(false)` on timeout.
pub fn wait_for_pid_exit(pid: u32, timeout: std::time::Duration) -> Result<bool> {
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    if pid == 0 {
        return Ok(true);
    }
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        if err == ERROR_INVALID_PARAMETER {
            return Ok(true);
        }
        return Err(NianovaError::Platform(format!(
            "OpenProcess({pid}) failed: error {err}"
        )));
    }
    let timeout_ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
    let wait_res = unsafe { WaitForSingleObject(handle, timeout_ms) };
    let last_err = unsafe { GetLastError() };
    unsafe {
        CloseHandle(handle);
    }
    match wait_res {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        other => Err(NianovaError::Platform(format!(
            "WaitForSingleObject({pid}) failed: result {other}, error {last_err}"
        ))),
    }
}

fn is_transient_spawn_lock_error(err: &std::io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32) from AV/indexer scans.
    matches!(err.raw_os_error(), Some(5) | Some(32))
}

/// Runs `ShellExecuteExW` synchronously with respect to process creation (`SEE_MASK_NOASYNC`)
/// and closes the returned process handle (`SEE_MASK_NOCLOSEPROCESS`).
fn shell_execute_detached_sync(
    exe: &Path,
    args: &[String],
    workdir: Option<&Path>,
    verb: &str,
    n_show: i32,
) -> std::io::Result<()> {
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };

    let params = args
        .iter()
        .map(|a| quote_win_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let to_wide_io = |s: &str| {
        to_wide_null(s)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))
    };
    let verb_w = to_wide_io(verb)?;
    let file_w = to_wide_io(&exe.to_string_lossy())?;
    let params_w = to_wide_io(&params)?;
    let dir_w = match workdir.or_else(|| exe.parent()) {
        Some(dir) => Some(to_wide_io(&dir.to_string_lossy())?),
        None => None,
    };

    // SAFETY: `SHELLEXECUTEINFOW` is zero-initializable; all string buffers live through the call.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb_w.as_ptr();
    info.lpFile = file_w.as_ptr();
    info.lpParameters = if params.is_empty() {
        ptr::null()
    } else {
        params_w.as_ptr()
    };
    info.lpDirectory = dir_w.as_ref().map_or(ptr::null(), Vec::as_ptr);
    info.nShow = n_show;

    // SAFETY: `info` and its string buffers are valid for the duration of the call.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if !info.hProcess.is_null() {
        // SAFETY: `SEE_MASK_NOCLOSEPROCESS` gives the caller ownership of `hProcess`.
        unsafe { CloseHandle(info.hProcess) };
    }
    Ok(())
}

/// Spawns `exe` detached from the current process console/job without waiting for it.
pub fn spawn_detached(exe: &Path, args: &[String], workdir: Option<&Path>) -> Result<()> {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::Foundation::ERROR_ELEVATION_REQUIRED;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    // Up to 5 attempts; cumulative backoff of 100+200+400+800 = 1.5s.
    const BACKOFF_MS: [u64; 4] = [100, 200, 400, 800];

    let build = |flags: u32| {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        if let Some(dir) = workdir {
            cmd.current_dir(dir);
        }
        cmd
    };

    let mut attempt = 0usize;
    loop {
        let result = match build(CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS).spawn() {
            Ok(_) => Ok(()),
            Err(first_err) => match build(DETACHED_PROCESS).spawn() {
                Ok(_) => Ok(()),
                Err(second_err) => {
                    if first_err.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED as i32) {
                        Err(first_err)
                    } else {
                        Err(second_err)
                    }
                }
            },
        };

        match result {
            Ok(()) => return Ok(()),
            Err(err) => {
                if err.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED as i32) {
                    return shell_execute_detached_sync(
                        exe,
                        args,
                        workdir,
                        "open",
                        SW_SHOWNORMAL,
                    )
                    .map_err(|shell_err| {
                        NianovaError::Platform(format!(
                            "failed to spawn {}: {err} (ShellExecute open fallback failed: {shell_err})",
                            exe.display()
                        ))
                    });
                }
                if attempt >= BACKOFF_MS.len() || !is_transient_spawn_lock_error(&err) {
                    return Err(NianovaError::Platform(format!(
                        "failed to spawn {}: {err}",
                        exe.display()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(BACKOFF_MS[attempt]));
                attempt += 1;
            }
        }
    }
}

fn quote_win_arg(arg: &str) -> String {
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

/// Launches `exe` with UAC elevation (`runas`) without waiting for exit.
///
/// Returns `Ok(false)` when the user cancels the UAC prompt.
pub fn spawn_elevated_detached(
    exe: &Path,
    args: &[String],
    workdir: Option<&Path>,
) -> Result<bool> {
    use windows_sys::Win32::Foundation::ERROR_CANCELLED;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    // Up to 5 attempts; cumulative backoff of 100+200+400+800 = 1.5s.
    const BACKOFF_MS: [u64; 4] = [100, 200, 400, 800];
    let mut attempt = 0usize;
    loop {
        match shell_execute_detached_sync(exe, args, workdir, "runas", SW_HIDE) {
            Ok(()) => return Ok(true),
            Err(err) => {
                if err.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                    return Ok(false);
                }
                if attempt >= BACKOFF_MS.len() || !is_transient_spawn_lock_error(&err) {
                    return Err(NianovaError::Platform(format!(
                        "failed to launch {} elevated: {err}",
                        exe.display()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(BACKOFF_MS[attempt]));
                attempt += 1;
            }
        }
    }
}

/// Checks whether `dir` is currently writable by creating and removing a probe file.
pub fn is_dir_writable(dir: &Path) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    if !dir.is_dir() {
        return false;
    }
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe = dir.join(format!(
        ".nianova-write-probe-{}-{nanos}-{seq}",
        std::process::id()
    ));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn is_process_elevated() -> bool {
    use std::mem::size_of;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
        || token.is_null()
    {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut ret_len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    unsafe {
        CloseHandle(token);
    }
    ok != 0 && elevation.TokenIsElevated != 0
}

fn is_protected_system_path(path: &Path) -> bool {
    let norm = normalize_data_root(path);
    let mut roots = vec![
        r"c:\program files".to_owned(),
        r"c:\program files (x86)".to_owned(),
        r"c:\programdata".to_owned(),
    ];
    for key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramData"] {
        if let Ok(val) = std::env::var(key)
            && !val.trim().is_empty()
        {
            roots.push(normalize_data_root(Path::new(val.trim())));
        }
    }
    roots
        .iter()
        .any(|root| norm == *root || norm.strip_prefix(root).is_some_and(|r| r.starts_with('\\')))
}

/// Returns `true` when the current process lacks write access to `dir` (or it is protected).
pub fn requires_elevation_for_dir(dir: &Path) -> bool {
    if is_process_elevated() {
        return false;
    }
    if is_protected_system_path(dir) {
        return true;
    }
    let mut probe_dir = Some(dir);
    while let Some(cur) = probe_dir {
        if cur.exists() {
            return !is_dir_writable(cur);
        }
        probe_dir = cur.parent();
    }
    true
}

fn query_uninstall_install_location(scope: crate::traits::InstalledScope) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
        RegOpenKeyExW, RegQueryValueExW,
    };

    let root = match scope {
        crate::traits::InstalledScope::User => HKEY_CURRENT_USER,
        crate::traits::InstalledScope::System => HKEY_LOCAL_MACHINE,
    };
    let subkey_w =
        to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Nianova").ok()?;
    let value_name_w = to_wide_null("InstallLocation").ok()?;
    let mut hkey: HKEY = ptr::null_mut();
    if unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) } != ERROR_SUCCESS {
        return None;
    }
    let mut value_type = 0u32;
    let mut byte_len = 0u32;
    let size_status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name_w.as_ptr(),
            ptr::null_mut(),
            &mut value_type,
            ptr::null_mut(),
            &mut byte_len,
        )
    };
    if size_status != ERROR_SUCCESS
        || byte_len == 0
        || (value_type != REG_SZ && value_type != REG_EXPAND_SZ)
    {
        unsafe {
            RegCloseKey(hkey);
        }
        return None;
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(size_of::<u16>())];
    let mut actual_bytes = (buf.len() * size_of::<u16>()) as u32;
    let read_status = unsafe {
        RegQueryValueExW(
            hkey,
            value_name_w.as_ptr(),
            ptr::null_mut(),
            &mut value_type,
            buf.as_mut_ptr().cast::<u8>(),
            &mut actual_bytes,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if read_status != ERROR_SUCCESS {
        return None;
    }
    let len_u16 = (actual_bytes as usize) / size_of::<u16>();
    let slice = &buf[..len_u16.min(buf.len())];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let path_str = OsString::from_wide(&slice[..end])
        .to_string_lossy()
        .trim()
        .to_owned();
    (!path_str.is_empty()).then(|| PathBuf::from(path_str))
}

fn parse_sc_qc_binary_path(output: &str) -> Option<PathBuf> {
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(after) = trimmed.strip_prefix("BINARY_PATH_NAME") else {
            continue;
        };
        let value = after.trim_start().strip_prefix(':')?.trim();
        if value.is_empty() {
            return None;
        }
        if let Some(rest) = value.strip_prefix('"') {
            let end = rest.find('"')?;
            let exe = &rest[..end];
            return (!exe.trim().is_empty()).then(|| PathBuf::from(exe));
        }
        let end = value
            .find(|c: char| c.is_whitespace())
            .unwrap_or(value.len());
        return (!value[..end].is_empty()).then(|| PathBuf::from(&value[..end]));
    }
    None
}

fn is_indexd_service_in_dir(install_dir: &Path) -> bool {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let Ok(output) = Command::new("sc.exe")
        .args(["qc", "NianovaIndexd"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let Some(exe) = parse_sc_qc_binary_path(&String::from_utf8_lossy(&output.stdout)) else {
        return false;
    };
    let norm_exe = normalize_data_root(&exe);
    let norm_dir = normalize_data_root(install_dir);
    norm_exe == norm_dir
        || norm_exe
            .strip_prefix(&norm_dir)
            .is_some_and(|rest| rest.starts_with('\\'))
}

/// Detects installation scope and whether `NianovaIndexd` resides inside `exe_dir`.
pub fn query_installed_app_info(exe_dir: &Path) -> Option<crate::traits::InstalledAppInfo> {
    use crate::traits::{InstalledAppInfo, InstalledScope};

    let norm_exe_dir = normalize_data_root(exe_dir);
    let scope = [InstalledScope::System, InstalledScope::User]
        .into_iter()
        .find(|scope| {
            query_uninstall_install_location(*scope)
                .is_some_and(|loc| normalize_data_root(&loc) == norm_exe_dir)
        })
        .unwrap_or_else(|| {
            if is_protected_system_path(exe_dir) {
                InstalledScope::System
            } else {
                InstalledScope::User
            }
        });
    let indexd_service_in_dir = is_indexd_service_in_dir(exe_dir);
    Some(InstalledAppInfo {
        scope,
        install_dir: exe_dir.to_path_buf(),
        indexd_service_in_dir,
    })
}

/// Acquires a session-local single-instance mutex keyed by `data_root`.
///
/// Returns `Ok(None)` when another instance already owns the mutex for the same
/// normalized data root.
pub fn try_acquire_single_instance(data_root: &Path) -> Result<Option<SingleInstanceGuard>> {
    let normalized = normalize_data_root(data_root);
    let hash = fnv1a_64(normalized.as_bytes());
    let mutex_name = format!("Local\\Nianova.SingleInstance.{hash:016x}");
    let wide_name = to_wide_null(&mutex_name)?;

    let handle = unsafe { CreateMutexW(ptr::null(), 0, wide_name.as_ptr()) };
    let last_err = unsafe { GetLastError() };
    if handle.is_null() {
        return Err(NianovaError::Platform(format!(
            "CreateMutexW failed for {mutex_name}: error {last_err}"
        )));
    }
    if last_err == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }

    Ok(Some(SingleInstanceGuard::new(WindowsSingleInstance {
        handle: handle as isize,
    })))
}

fn normalize_data_root(data_root: &Path) -> String {
    let raw = if let Ok(canon) = fs::canonicalize(data_root) {
        canon
    } else {
        let abs = if data_root.is_absolute() {
            data_root.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(data_root))
                .unwrap_or_else(|_| data_root.to_path_buf())
        };
        let mut cleaned = PathBuf::new();
        for comp in abs.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    cleaned.pop();
                }
                other => cleaned.push(other.as_os_str()),
            }
        }
        cleaned
    };

    let mut s = raw.to_string_lossy().replace('/', "\\");
    if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
        s = format!("\\\\{rest}");
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        s = rest.to_string();
    }
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s.to_lowercase()
}

struct ComInitGuard {
    uninit: bool,
}

impl ComInitGuard {
    fn init_sta() -> Result<Self> {
        let hr = unsafe {
            CoInitializeEx(
                ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self { uninit: true })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self { uninit: false })
        } else {
            Err(NianovaError::Platform(format!(
                "CoInitializeEx failed with HRESULT {hr:#x}"
            )))
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct PidlGuard(*mut ITEMIDLIST);

impl Drop for PidlGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ILFree(self.0) };
        }
    }
}

fn drive_root_for_path(path: &Path) -> Result<String> {
    if !path.is_absolute() {
        return Err(NianovaError::InvalidInput(format!(
            "move_to_trash requires an absolute path: {}",
            path.display()
        )));
    }
    if path.parent().is_none() {
        return Err(NianovaError::InvalidInput(format!(
            "move_to_trash refuses to delete a drive root: {}",
            path.display()
        )));
    }
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(NianovaError::InvalidInput(format!(
            "path has no Windows drive or share prefix: {}",
            path.display()
        )));
    };
    match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Ok(format!("{}:\\", drive as char)),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Ok(format!(
            "\\\\{}\\{}\\",
            server.to_string_lossy(),
            share.to_string_lossy()
        )),
        _ => Err(NianovaError::InvalidInput(format!(
            "unsupported path prefix for move_to_trash: {}",
            path.display()
        ))),
    }
}

fn drive_type_label(drive_type: u32) -> &'static str {
    match drive_type {
        DRIVE_UNKNOWN => "unknown",
        DRIVE_NO_ROOT_DIR => "invalid root",
        DRIVE_REMOVABLE => "removable",
        DRIVE_REMOTE => "network",
        DRIVE_CDROM => "optical",
        DRIVE_RAMDISK => "ramdisk",
        _ => "non-fixed",
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
        WS_EX_TRANSPARENT, WS_POPUP,
    };

    struct HiddenWindow(*mut c_void);

    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            // SAFETY: This test owns the HWND and runs on its creating thread.
            unsafe { DestroyWindow(self.0) };
        }
    }

    fn assert_click_through_style_round_trip(extra_style: u32) {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: The class is a terminated built-in class name. The popup stays hidden.
        let window = HiddenWindow(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | extra_style,
                class.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                10,
                10,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        });
        assert!(!window.0.is_null());
        // SAFETY: The RAII guard keeps the window alive throughout the test.
        let styles = || unsafe { GetWindowLongPtrW(window.0, GWL_EXSTYLE) };
        let original = styles();
        let mask = (WS_EX_LAYERED | WS_EX_TRANSPARENT) as isize;
        let required = (WS_EX_TOOLWINDOW | extra_style) as isize;
        assert_eq!(original & required, required);
        assert_eq!(original & mask, 0);
        let hwnd = window.0 as isize;
        assert!(WindowsWindowShim::set_window_click_through(hwnd, true));
        assert_eq!(styles(), original | mask);
        assert!(WindowsWindowShim::set_window_click_through(hwnd, true));
        assert_eq!(styles(), original | mask);
        assert!(WindowsWindowShim::set_window_click_through(hwnd, false));
        assert_eq!(styles(), original);
    }

    #[test]
    fn click_through_toggles_styles_on_a_hidden_owned_window() {
        assert_click_through_style_round_trip(0);
        assert!(!WindowsWindowShim::set_window_click_through(0, true));
    }

    #[test]
    fn click_through_preserves_no_redirection_bitmap_on_a_hidden_window() {
        assert_click_through_style_round_trip(WS_EX_NOREDIRECTIONBITMAP);
    }

    #[test]
    fn dwm_corner_preference_maps_all_variants_and_null_hwnd_fails() {
        assert_eq!(
            dwm_corner_preference(WindowCornerStyle::Default),
            DWMWCP_DEFAULT
        );
        assert_eq!(
            dwm_corner_preference(WindowCornerStyle::Round),
            DWMWCP_ROUND
        );
        assert_eq!(
            dwm_corner_preference(WindowCornerStyle::RoundSmall),
            DWMWCP_ROUNDSMALL
        );
        assert_eq!(
            dwm_corner_preference(WindowCornerStyle::DoNotRound),
            DWMWCP_DONOTROUND
        );

        assert_eq!(dwm_corner_preference(WindowCornerStyle::Default).0, 0);
        assert_eq!(dwm_corner_preference(WindowCornerStyle::DoNotRound).0, 1);
        assert_eq!(dwm_corner_preference(WindowCornerStyle::Round).0, 2);
        assert_eq!(dwm_corner_preference(WindowCornerStyle::RoundSmall).0, 3);

        assert!(!WindowsWindowShim::set_window_corner_style(
            0,
            WindowCornerStyle::Round
        ));
    }

    #[test]
    fn client_bounds_correction_accounts_for_negative_origin_and_frame_margins() {
        let outer = PhysRect {
            x: -2560,
            y: -8,
            w: 4107,
            h: 1617,
        };
        let client = PhysRect {
            x: -2556,
            y: -4,
            w: 4099,
            h: 1609,
        };
        let target = PhysRect {
            x: -2560,
            y: 0,
            w: 2560,
            h: 1600,
        };
        assert_eq!(
            outer_for_client(target, outer, client),
            Some(PhysRect {
                x: -2564,
                y: -4,
                w: 2568,
                h: 1608,
            })
        );
    }
    #[test]
    fn scan_start_menu_filters_and_finds_deep_shortcuts() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("Alpha.lnk"), b"").unwrap();
        fs::write(root.join("alpha.exe"), b"").unwrap(); // distinct executable using the same stem
        fs::write(root.join("Beta.url"), b"").unwrap();
        fs::write(root.join("Readme.txt"), b"").unwrap();
        fs::write(root.join("Uninstall Alpha.lnk"), b"").unwrap();
        fs::write(root.join("卸载 Beta.lnk"), b"").unwrap();

        let d1 = root.join("d1");
        let d2 = d1.join("d2");
        let d3 = d2.join("d3");
        let d4 = d3.join("d4");
        let d5 = d4.join("d5");
        fs::create_dir_all(&d5).unwrap();
        fs::write(d4.join("AtLimit.exe"), b"").unwrap();
        fs::write(d5.join("TooDeep.exe"), b"").unwrap();

        let entries = WindowsFileOps.discover_apps(&crate::AppDiscoveryOptions {
            start_menu: vec![root.to_owned()],
            ..Default::default()
        });

        let mut names: Vec<String> = entries
            .iter()
            .map(|e| e.file().unwrap().name.to_lowercase())
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["alpha", "alpha", "atlimit", "beta", "toodeep"]);
        assert!(
            entries
                .iter()
                .all(|e| e.file().unwrap().category == FileCategory::App)
        );
    }

    #[test]
    fn app_discovery_keeps_programs_named_uninstaller() {
        let tmp = tempfile::tempdir().unwrap();
        let start = tmp.path().join("Start Menu");
        let installed = tmp.path().join("Programs");
        fs::create_dir(&start).unwrap();
        fs::create_dir(&installed).unwrap();
        for name in [
            "HiBit Uninstaller.lnk",
            "Geek Uninstaller.lnk",
            "Uninstall HiBit.lnk",
            "卸载HiBit Uninstaller.lnk",
        ] {
            fs::write(start.join(name), []).unwrap();
        }
        for name in [
            "HiBitUninstaller.exe",
            "uninstall.exe",
            "unins001.exe",
            "setup.exe",
            "updater.exe",
        ] {
            fs::write(installed.join(name), []).unwrap();
        }
        let apps = WindowsFileOps.discover_apps(&crate::AppDiscoveryOptions {
            start_menu: vec![start],
            install_roots: vec![installed],
            ..Default::default()
        });
        let names: Vec<_> = apps
            .iter()
            .map(|app| app.file().unwrap().name.as_str())
            .collect();
        assert_eq!(
            names,
            ["Geek Uninstaller", "HiBit Uninstaller", "HiBitUninstaller"]
        );
    }

    #[test]
    fn normalize_data_root_handles_case_slashes_and_extended_prefix() {
        let a = normalize_data_root(Path::new(r"\\?\C:\Users\Test\Data\"));
        let b = normalize_data_root(Path::new(r"c:/users/test/data"));
        let c = normalize_data_root(Path::new(r"C:\Users\Test\foo\..\Data"));
        assert_eq!(a, r"c:\users\test\data");
        assert_eq!(a, b);
        assert_eq!(a, c);
    }

    #[test]
    #[ignore = "creates a local Windows directory junction using Windows PowerShell"]
    fn launcher_resolves_a_shortcut_target_through_a_local_junction() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("git-version");
        let alias = temp.path().join("current");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("git-gui.exe"), b"fixture").unwrap();
        let result = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "New-Item -ItemType Junction -Path $env:NIANOVA_TEST_LINK -Target $env:NIANOVA_TEST_TARGET -ErrorAction Stop | Out-Null"])
            .env("NIANOVA_TEST_LINK", &alias)
            .env("NIANOVA_TEST_TARGET", &real)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let target = alias.join("git-gui.exe");
        let launch =
            app_discovery::checked_launch_target(target.clone(), Some(String::new()), &|_| true)
                .unwrap();
        assert_eq!(launch.path, target);
        assert_eq!(
            normalize_data_root(launch.resolved_path.as_deref().unwrap()),
            normalize_data_root(&real.join("git-gui.exe"))
        );
        for excluded in [&alias, &real] {
            assert!(
                app_discovery::checked_launch_target(target.clone(), None, &|candidate| {
                    !candidate
                        .path
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&excluded.to_string_lossy())
                })
                .is_none()
            );
        }
    }

    #[test]
    fn launcher_merges_only_equivalent_targets() {
        use crate::{AppDiscoveryBatch, AppDiscoverySource, AppLaunchTarget, DiscoveredAppTarget};
        let tmp = tempfile::tempdir().unwrap();
        let start = tmp.path().join("Programs");
        fs::create_dir(&start).unwrap();
        let target = tmp.path().join("editor.exe");
        fs::write(&target, b"fixture").unwrap();
        for name in ["Editor", "Profile A", "Profile B"] {
            fs::write(start.join(format!("{name}.lnk")), b"fixture").unwrap();
        }
        let mut entries = app_discovery::discover_files(
            &crate::AppDiscoveryOptions {
                start_menu: vec![start.clone()],
                install_roots: vec![tmp.path().to_owned()],
                ..Default::default()
            },
            Default::default(),
            &|_| true,
        );
        for entry in &mut entries {
            let file = entry.file().unwrap();
            if file.extension == "lnk" {
                entry.launch_target = Some(AppLaunchTarget {
                    path: target.clone(),
                    resolved_path: None,
                    activity_ts: 0,
                    arguments: Some(
                        match file.name.as_str() {
                            "Profile A" => "--profile=a",
                            "Profile B" => "--profile=b",
                            _ => "",
                        }
                        .into(),
                    ),
                    size_bytes: 7,
                    is_hidden: false,
                    is_system: false,
                });
            }
        }
        let launcher = entries
            .iter()
            .find(|entry| entry.file().unwrap().name == "Editor")
            .unwrap();
        let mut shell = launcher.clone();
        shell.target = DiscoveredAppTarget::Shell {
            aumid: "Desktop.Editor".into(),
            display_name: "Editor App".into(),
        };
        let all = crate::merge_app_discovery(&[
            AppDiscoveryBatch {
                source: AppDiscoverySource::AppsFolder,
                entries: vec![shell],
                complete: true,
            },
            AppDiscoveryBatch {
                source: AppDiscoverySource::StartMenu(start),
                entries,
                complete: true,
            },
        ]);
        let names: Vec<_> = all
            .iter()
            .map(|app| app.file().unwrap().name.as_str())
            .collect();
        assert_eq!(names, ["Editor", "Profile A", "Profile B"]);
    }

    #[test]
    fn app_discovery_deep_registered_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let personal = tmp.path().join("personal");
        let public = tmp.path().join("public");
        for (root, name) in [(&personal, "personal.exe"), (&public, "public.exe")] {
            let nested = root.join("a/b/c/d/e/f");
            fs::create_dir_all(&nested).unwrap();
            fs::write(nested.join(name), []).unwrap();
        }
        let outside = tmp.path().join("outside.exe");
        fs::write(&outside, []).unwrap();
        let apps = app_discovery::discover_files(
            &crate::AppDiscoveryOptions {
                start_menu: vec![personal, public],
                ..Default::default()
            },
            app_discovery::RegisteredApps {
                incomplete: false,
                executables: vec![outside],
                install_dirs: vec![],
            },
            &|_| true,
        );
        assert_eq!(
            apps.iter()
                .map(|app| app.file().unwrap().name.as_str())
                .collect::<Vec<_>>(),
            ["outside", "personal", "public"]
        );
    }

    #[test]
    fn app_discovery_rejects_broad_or_excluded_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let excluded = tmp.path().join("excluded");
        fs::create_dir(&excluded).unwrap();
        let program = excluded.join("hidden.exe");
        fs::write(&program, []).unwrap();
        let apps = app_discovery::discover_files(
            &Default::default(),
            app_discovery::RegisteredApps {
                incomplete: false,
                executables: vec![program],
                install_dirs: vec![tmp.path().to_owned()],
            },
            &|candidate| candidate.path != excluded,
        );
        assert!(apps.is_empty());
        for path in [
            r"C:\",
            r"\\server\share\Install",
            r"\\.\C:\Install",
            r"C:\Windows",
        ] {
            assert!(
                !app_discovery::is_install_directory(
                    Path::new(path),
                    &[PathBuf::from(r"C:\Windows")]
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn scope_app_same_name_and_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        let install = tmp.path().join("install");
        let system = tmp.path().join("system");
        for dir in [&one, &two, &install, &system] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(one.join("Editor.lnk"), []).unwrap();
        fs::write(two.join("Editor.lnk"), []).unwrap();
        fs::write(install.join("uninstall.exe"), []).unwrap();
        fs::create_dir_all(install.join("a/b/c/d/e")).unwrap();
        fs::write(install.join("a/b/c/d/e/deep.exe"), []).unwrap();
        fs::write(system.join("tool.exe"), []).unwrap();
        let apps = WindowsFileOps.discover_apps(&crate::AppDiscoveryOptions {
            start_menu: vec![one.clone(), one, two],
            install_roots: vec![install],
            system_dir: Some(system),
            ..Default::default()
        });
        assert_eq!(
            apps.iter()
                .filter(|app| app.file().unwrap().name == "Editor")
                .count(),
            2
        );
        assert!(
            !apps
                .iter()
                .any(|app| app.file().unwrap().name == "uninstall")
        );
        assert!(apps.iter().any(|app| app.file().unwrap().name == "tool"
            && app.scope == crate::BuiltinAppScope::SystemTools));
    }

    #[test]
    fn dedup_existing_dirs_filters_missing_and_case_duplicates() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = tmp.path().join("Docs");
        let a_upper = PathBuf::from(a.to_string_lossy().to_uppercase());
        let b = tmp.path().join("Downloads");
        let missing = tmp.path().join("DoesNotExist");
        let file = tmp.path().join("not_a_dir.txt");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(&file, b"x").unwrap();

        let result = dedup_existing_dirs([
            Some(a.clone()),
            Some(a_upper),
            Some(missing),
            Some(file),
            Some(b.clone()),
            None,
        ]);
        assert_eq!(result, vec![a, b]);
    }

    #[test]
    fn icon_png_honors_mask_padding_color_and_alpha() {
        let mut pixels = [10, 20, 30, 0].repeat(4);
        apply_mask_bits(2, 2, &mut pixels, &[0x80, 0, 0, 0, 0x40, 0, 0, 0], 4);
        let bytes = encode_bgra_png(2, 2, pixels, 32, true).unwrap().unwrap();
        let image = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert_eq!(image.dimensions(), (2, 2));
        assert_eq!(image.get_pixel(1, 0).0, [30, 20, 10, 255]);
        assert_eq!(
            image.pixels().map(|px| px[3]).collect::<Vec<_>>(),
            [0, 255, 255, 0]
        );
        let bytes = encode_bgra_png(1, 1, vec![10, 20, 30, 0], 32, true)
            .unwrap()
            .unwrap();
        assert_eq!(
            image::load_from_memory(&bytes)
                .unwrap()
                .into_rgba8()
                .as_raw(),
            &[30, 20, 10, 0]
        );
    }

    #[test]
    fn icon_png_bounds_dimensions_and_rejects_missing_pixels() {
        let bytes = encode_bgra_png(64, 32, [1, 2, 3, 255].repeat(64 * 32), 32, false)
            .unwrap()
            .unwrap();
        let image = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert_eq!(image.dimensions(), (32, 16));
        assert!(
            encode_bgra_png(2, 2, vec![0; 4], 32, false)
                .unwrap()
                .is_none()
        );
        assert!(
            encode_bgra_png(1, 1, vec![0; 4], 0, false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    #[ignore = "requires a Windows desktop with Notepad and Shell icon extraction"]
    fn shgetfileinfo_fallback_extracts_valid_png_for_notepad() {
        let notepad = PathBuf::from(std::env::var_os("SystemRoot").expect("Windows SystemRoot"))
            .join("System32/notepad.exe");
        assert!(notepad.is_file(), "missing {}", notepad.display());
        let _com = ComInitGuard::init_sta().unwrap();
        let wide = path_to_wide_null(&shell_parsing_path(&notepad)).unwrap();
        let png_bytes = shgetfileinfo_icon_png(&wide, 32)
            .unwrap()
            .expect("expected SHGetFileInfoW icon PNG for notepad.exe");
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&png_bytes).unwrap();
        assert!(decoded.width() > 0 && decoded.width() <= 32);
        assert!(decoded.height() > 0 && decoded.height() <= 32);
    }

    #[test]
    fn decode_monochrome_icon_mask_handles_all_four_and_xor_combinations() {
        let mask_bits = [0x90, 0xFF, 0x30, 0x00];
        let rgba = decode_monochrome_icon_mask(4, 1, &mask_bits, 2);
        assert_eq!(
            rgba,
            vec![
                0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255,
            ]
        );
    }
}
