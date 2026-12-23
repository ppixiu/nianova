//! Windows implementations of Nianlai platform traits.

pub mod clipboard;
pub mod ipc;
pub mod usn;
pub(crate) mod volumes;

pub use clipboard::WindowsClipboard;

use std::collections::HashSet;
use std::ffi::{OsString, c_void};
use std::fs;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr;
use std::slice;

#[cfg(test)]
use nianlai_ext_sdk::FileCategory;
use nianlai_ext_sdk::{FileEntry, NianlaiError, Result};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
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
};
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
    DRIVE_UNKNOWN,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING, FOLDERID_ProgramData, ILCreateFromPathW, ILFree,
    SHCreateItemFromParsingName, SHFILEINFOW, SHFILEOPSTRUCTW, SHFileOperationW, SHGFI_ICON,
    SHGFI_LARGEICON, SHGetFileInfoW, SHGetKnownFolderPath, SHOpenFolderAndSelectItems, SIIGBF,
    SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GWL_EXSTYLE, GetClientRect, GetCursorPos, GetForegroundWindow, GetIconInfo,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HICON,
    HWND_TOPMOST, ICON_BIG, ICON_SMALL, ICONINFO, IMAGE_ICON, IsWindowVisible, LR_DEFAULTCOLOR,
    LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SPI_GETWORKAREA,
    SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, SystemParametersInfoW, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_SETICON,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows_sys::core::{GUID, HRESULT};

use crate::traits::{
    AppDirsBackend, FileOpsBackend, PlatformWindowShim, SingleInstanceGuard, ThumbnailProvider,
    validate_new_file_name,
};
use crate::types::PhysRect;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
mod app_discovery;
pub(crate) mod capture;
mod capture_color;
mod shell_apps;

fn as_hwnd(hwnd: isize) -> *mut c_void {
    hwnd as *mut c_void
}

pub(crate) fn to_wide_null(s: &str) -> Result<Vec<u16>> {
    if s.contains('\0') {
        return Err(NianlaiError::InvalidInput(format!(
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
        return Err(NianlaiError::InvalidInput(format!(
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
        dirs::data_local_dir()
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
            dirs::desktop_dir(),
            dirs::document_dir(),
            dirs::download_dir(),
        ])
    }
    fn default_search_locations(&self) -> crate::DefaultSearchLocations {
        use windows_sys::Win32::UI::Shell::{
            FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads,
            FOLDERID_LocalAppData, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_ProgramFiles,
            FOLDERID_ProgramFilesX86, FOLDERID_Programs, FOLDERID_Videos,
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
            system_dir: windows_system_directory(),
        }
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
            return Err(NianlaiError::Platform(format!(
                "ShellExecuteW failed for {} with code {ret}",
                path.display()
            )));
        }
        Ok(())
    }

    fn reveal_in_explorer(&self, path: &Path) -> Result<()> {
        let _com = ComInitGuard::init_sta()?;
        let wide = path_to_wide_null(path)?;
        let pidl = PidlGuard(unsafe { ILCreateFromPathW(wide.as_ptr()) });
        if pidl.0.is_null() {
            return Err(NianlaiError::Platform(format!(
                "ILCreateFromPathW failed for {}",
                path.display()
            )));
        }
        // Passing cidl = 0 with a fully qualified item PIDL opens the parent folder
        // and selects that item, handling commas, spaces, Unicode, and long paths.
        let hr = unsafe { SHOpenFolderAndSelectItems(pidl.0, 0, ptr::null(), 0) };
        if hr < 0 {
            return Err(NianlaiError::Platform(format!(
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
            return Err(NianlaiError::Platform(format!(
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
            return Err(NianlaiError::Platform(format!(
                "SHFileOperationW failed for {} with code {ret:#x}",
                path.display()
            )));
        }
        if op.fAnyOperationsAborted != 0 {
            return Err(NianlaiError::Platform(format!(
                "move to trash was aborted for {}",
                path.display()
            )));
        }
        Ok(())
    }

    fn rename_path(&self, path: &Path, new_name: &str) -> Result<PathBuf> {
        let valid = validate_new_file_name(new_name)?;
        let parent = path.parent().ok_or_else(|| {
            NianlaiError::InvalidInput(format!("path has no parent directory: {}", path.display()))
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
                return Err(NianlaiError::Conflict(format!(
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

fn shgetfileinfo_icon_png(wide: &[u16], target_px: u32) -> Result<Option<Vec<u8>>> {
    // Keep missing Shell resources optional. The desktop integration test reports
    // the failed stage without changing the application's fallback contract.
    let unavailable = |_stage: &str| {
        #[cfg(test)]
        eprintln!("Shell icon unavailable at {_stage}");
        Ok(None)
    };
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
        return unavailable("SHGetFileInfoW");
    }
    let icon = HIconGuard(shfi.hIcon);

    let mut info = ICONINFO {
        fIcon: 0,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: ptr::null_mut(),
        hbmColor: ptr::null_mut(),
    };
    // SAFETY: `icon.0` is a valid `HICON` owned by `icon`.
    if unsafe { GetIconInfo(icon.0, &mut info) } == 0 {
        return unavailable("GetIconInfo");
    }
    let hbm_color = HBitmapGuard(info.hbmColor);
    let hbm_mask = HBitmapGuard(info.hbmMask);
    if hbm_color.0.is_null() {
        return unavailable("missing color bitmap");
    }

    let Some((width, height)) = read_bitmap_dimensions(hbm_color.0) else {
        return unavailable("GetObjectW");
    };
    if width > MAX_SHELL_BITMAP_DIM || height > MAX_SHELL_BITMAP_DIM {
        return unavailable("oversized bitmap");
    }

    let dc = MemoryDcGuard(unsafe { CreateCompatibleDC(ptr::null_mut()) });
    if dc.0.is_null() {
        return unavailable("CreateCompatibleDC");
    }
    let Some(mut pixels) = read_bgra_dib(dc.0, hbm_color.0, width, height) else {
        return unavailable("GetDIBits");
    };

    let all_alpha_zero = pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0);
    let mask_applied = if all_alpha_zero && !hbm_mask.0.is_null() {
        apply_icon_mask_alpha(dc.0, hbm_mask.0, width, height, &mut pixels)
    } else {
        false
    };

    encode_bgra_png(width, height, pixels, target_px, mask_applied)
}

fn shell_icon_png(path: &Path, target_px: u32) -> Result<Option<Vec<u8>>> {
    let _com = ComInitGuard::init_sta()?;
    let wide = path_to_wide_null(&shell_parsing_path(path))?;
    if let Ok(Some(bytes)) =
        shell_item_image_png(&wide, target_px, SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT)
    {
        return Ok(Some(bytes));
    }
    shgetfileinfo_icon_png(&wide, target_px)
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
        if !path.exists() {
            return Ok(None);
        }
        let target = size_px.clamp(crate::thumbnail::MIN_THUMBNAIL_PX, MAX_ICON_PX);
        shell_icon_png(path, target)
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

/// Acquires a session-local single-instance mutex keyed by `data_root`.
///
/// Returns `Ok(None)` when another instance already owns the mutex for the same
/// normalized data root.
pub fn try_acquire_single_instance(data_root: &Path) -> Result<Option<SingleInstanceGuard>> {
    let normalized = normalize_data_root(data_root);
    let hash = fnv1a_64(normalized.as_bytes());
    let mutex_name = format!("Local\\Nianlai.SingleInstance.{hash:016x}");
    let wide_name = to_wide_null(&mutex_name)?;

    let handle = unsafe { CreateMutexW(ptr::null(), 0, wide_name.as_ptr()) };
    let last_err = unsafe { GetLastError() };
    if handle.is_null() {
        return Err(NianlaiError::Platform(format!(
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
            Err(NianlaiError::Platform(format!(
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
        return Err(NianlaiError::InvalidInput(format!(
            "move_to_trash requires an absolute path: {}",
            path.display()
        )));
    }
    if path.parent().is_none() {
        return Err(NianlaiError::InvalidInput(format!(
            "move_to_trash refuses to delete a drive root: {}",
            path.display()
        )));
    }
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(NianlaiError::InvalidInput(format!(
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
        _ => Err(NianlaiError::InvalidInput(format!(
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
                "New-Item -ItemType Junction -Path $env:NIANLAI_TEST_LINK -Target $env:NIANLAI_TEST_TARGET -ErrorAction Stop | Out-Null"])
            .env("NIANLAI_TEST_LINK", &alias)
            .env("NIANLAI_TEST_TARGET", &real)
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
}
