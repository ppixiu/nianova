use std::mem::size_of;
use std::ptr::null_mut;

use nianova_ext_sdk::{NianovaError, Result, ScreenMonitor, ScreenRect};
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_HIGHLIGHT, CombineRgn, CreateRectRgn, DeleteObject, GetMonitorInfoW, GetSysColorBrush,
    HMONITOR, HRGN, MONITORINFO, RGN_DIFF, RGN_ERROR, SetWindowRgn,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowRect, HTTRANSPARENT, HWND_TOPMOST,
    LWA_ALPHA, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes,
    SetWindowPos, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: *const u16 = windows_sys::w!("Nianova.CaptureOutline");

struct DpiScope(DPI_AWARENESS_CONTEXT);

impl Drop for DpiScope {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

struct Region(HRGN);

impl Region {
    fn new(left: i32, top: i32, right: i32, bottom: i32) -> Result<Self> {
        let region = unsafe { CreateRectRgn(left, top, right, bottom) };
        if region.is_null() {
            return Err(native_error("CreateRectRgn"));
        }
        Ok(Self(region))
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.0) };
    }
}

/// A native capture outline owned by the UI thread that created it.
pub struct NativeCaptureBorder(HWND);

impl NativeCaptureBorder {
    pub fn hwnd(&self) -> isize {
        self.0 as isize
    }

    pub fn open(monitor: ScreenMonitor, region: ScreenRect) -> Result<Option<Self>> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.is_null() {
            return Err(native_error("SetThreadDpiAwarenessContext"));
        }
        let _dpi = DpiScope(previous);

        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor.id as usize as HMONITOR, &mut info) } == 0 {
            return Err(native_error("GetMonitorInfoW"));
        }
        let screen = info.rcMonitor;
        let bounds = monitor.bounds;
        if (
            screen.left,
            screen.top,
            i64::from(screen.right),
            i64::from(screen.bottom),
        ) != (
            bounds.x,
            bounds.y,
            i64::from(bounds.x) + i64::from(bounds.width),
            i64::from(bounds.y) + i64::from(bounds.height),
        ) {
            return Err(NianovaError::Platform(
                "长截图边框所在的显示器已变化".into(),
            ));
        }
        let right = i64::from(region.x) + i64::from(region.width);
        let bottom = i64::from(region.y) + i64::from(region.height);
        if region.width == 0
            || region.height == 0
            || region.x < screen.left
            || region.y < screen.top
            || right > i64::from(screen.right)
            || bottom > i64::from(screen.bottom)
        {
            return Err(NianovaError::InvalidInput(
                "长截图边框选区超出显示器".into(),
            ));
        }
        let right = right as i32;
        let bottom = bottom as i32;
        let x = region.x.saturating_sub(3).max(screen.left);
        let y = region.y.saturating_sub(3).max(screen.top);
        let outer_right = right.saturating_add(3).min(screen.right);
        let outer_bottom = bottom.saturating_add(3).min(screen.bottom);
        if (x, y, outer_right, outer_bottom) == (region.x, region.y, right, bottom) {
            return Ok(None);
        }
        let (Some(width), Some(height)) = (outer_right.checked_sub(x), outer_bottom.checked_sub(y))
        else {
            return Err(NianovaError::InvalidInput(
                "长截图边框尺寸超出系统范围".into(),
            ));
        };
        let outline = Region::new(0, 0, width, height)?;
        let hole = Region::new(region.x - x, region.y - y, right - x, bottom - y)?;
        if unsafe { CombineRgn(outline.0, outline.0, hole.0, RGN_DIFF) } == RGN_ERROR {
            return Err(native_error("CombineRgn"));
        }

        let instance = unsafe { GetModuleHandleW(null_mut()) };
        if instance.is_null() {
            return Err(native_error("GetModuleHandleW"));
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(border_proc),
            hInstance: instance,
            hbrBackground: unsafe { GetSysColorBrush(COLOR_HIGHLIGHT) },
            lpszClassName: CLASS,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0
            && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
        {
            return Err(native_error("RegisterClassW"));
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                CLASS,
                CLASS,
                WS_POPUP,
                x,
                y,
                width,
                height,
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            )
        };
        if hwnd.is_null() {
            return Err(native_error("CreateWindowExW"));
        }
        let window = Self(hwnd);
        if unsafe { SetWindowRgn(hwnd, outline.0, 0) } == 0 {
            return Err(native_error("SetWindowRgn"));
        }
        // Win32 owns the outline region after a successful SetWindowRgn.
        std::mem::forget(outline);
        if unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) } == 0 {
            return Err(native_error("SetLayeredWindowAttributes"));
        }
        if unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        } == 0
        {
            return Err(native_error("SetWindowPos"));
        }
        let mut actual = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut actual) } == 0 {
            return Err(native_error("GetWindowRect"));
        }
        if (actual.left, actual.top, actual.right, actual.bottom)
            != (x, y, outer_right, outer_bottom)
        {
            return Err(NianovaError::Platform(format!(
                "长截图边框位置不符，预期 ({x}, {y}, {outer_right}, {outer_bottom})，实际 ({}, {}, {}, {})",
                actual.left, actual.top, actual.right, actual.bottom
            )));
        }
        Ok(Some(window))
    }
}

impl Drop for NativeCaptureBorder {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

unsafe extern "system" fn border_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCHITTEST {
        return HTTRANSPARENT as LRESULT;
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn native_error(step: &str) -> NianovaError {
    let code = unsafe { GetLastError() };
    NianovaError::Platform(format!("长截图边框 {step} 失败 (Win32 {code})"))
}
