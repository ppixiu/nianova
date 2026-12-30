//! Native Win32 system tray backend using `Shell_NotifyIconW` and a hidden top-level window.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::slice;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_channel::Sender;
use nianova_ext_sdk::{NianovaError, Result};
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateIconIndirect, CreateWindowExW, DBT_DEVICEARRIVAL,
    DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_VOLUME, DEV_BROADCAST_HDR, DefWindowProcW, DestroyIcon,
    DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, HICON, ICONINFO, RegisterClassExW,
    RegisterWindowMessageW, SetWindowLongPtrW, WM_APP, WM_CREATE, WM_DEVICECHANGE, WM_LBUTTONUP,
    WM_MBUTTONUP, WM_NCDESTROY, WM_RBUTTONUP, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED,
};

use crate::types::{PhysRect, TrayEvent, TrayMouseButton};

const TRAY_CLASS_NAME: &str = "NianovaTrayMessageWindow";
const TRAY_CALLBACK_MSG: u32 = WM_APP + 0x42;
const TRAY_ICON_ID: u32 = 1;
const SZ_TIP_CAPACITY: usize = 128;

type DeviceChangeCallback = dyn Fn() + Send + Sync;

static TRAY_SENDER: OnceLock<Mutex<Option<Sender<TrayEvent>>>> = OnceLock::new();
static DEVICE_CHANGE_HANDLER: OnceLock<Mutex<Option<Arc<DeviceChangeCallback>>>> = OnceLock::new();
static TASKBAR_CREATED_MSG: OnceLock<u32> = OnceLock::new();

fn tray_sender_slot() -> &'static Mutex<Option<Sender<TrayEvent>>> {
    TRAY_SENDER.get_or_init(|| Mutex::new(None))
}

fn device_change_slot() -> &'static Mutex<Option<Arc<DeviceChangeCallback>>> {
    DEVICE_CHANGE_HANDLER.get_or_init(|| Mutex::new(None))
}

struct TrayState {
    icon: HICON,
    u_id: u32,
    tooltip: Mutex<String>,
}

/// Owns the application's static system tray icon on the event-loop thread.
pub struct TrayBackend {
    hwnd: HWND,
    state: Box<TrayState>,
}

impl TrayBackend {
    /// Creates a tray icon from raw 32-bit RGBA pixel data.
    pub fn from_rgba(tooltip: &str, rgba: Vec<u8>, width: u32, height: u32) -> Result<Self> {
        let hicon = create_icon_from_rgba(&rgba, width, height)?;

        let state = Box::new(TrayState {
            icon: hicon,
            u_id: TRAY_ICON_ID,
            tooltip: Mutex::new(tooltip.to_owned()),
        });

        // SAFETY: GetModuleHandleW(NULL) returns the current executable's module handle.
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
        if hinstance.is_null() {
            // SAFETY: hicon was created by create_icon_from_rgba and not yet owned elsewhere.
            unsafe {
                DestroyIcon(hicon);
            }
            return Err(NianovaError::Platform(format!(
                "GetModuleHandleW failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let class_w = match wide_nul(TRAY_CLASS_NAME) {
            Ok(v) => v,
            Err(err) => {
                // SAFETY: hicon was created by create_icon_from_rgba.
                unsafe {
                    DestroyIcon(hicon);
                }
                return Err(err);
            }
        };
        // SAFETY: WNDCLASSEXW is zero-initializable; pointers stay alive for the call.
        let mut wc: WNDCLASSEXW = unsafe { std::mem::zeroed() };
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(tray_wnd_proc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_w.as_ptr();
        // SAFETY: registering a process-local window class.
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            // SAFETY: retrieving last error after RegisterClassExW failed.
            let err = unsafe { GetLastError() };
            if err != ERROR_CLASS_ALREADY_EXISTS {
                // SAFETY: hicon was created by create_icon_from_rgba.
                unsafe {
                    DestroyIcon(hicon);
                }
                return Err(NianovaError::Platform(format!(
                    "RegisterClassExW for tray window failed with error {err}"
                )));
            }
        }

        let state_ptr = (&*state as *const TrayState).cast::<c_void>();
        // Hidden (never shown, no WS_VISIBLE), non-message-only top-level window.
        // SAFETY: class is registered and buffers stay alive for CreateWindowExW.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_w.as_ptr(),
                class_w.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                state_ptr,
            )
        };
        if hwnd.is_null() {
            // SAFETY: hwnd was not created; hicon is owned locally and freed once.
            unsafe {
                DestroyIcon(hicon);
            }
            return Err(NianovaError::Platform(format!(
                "CreateWindowExW for tray window failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let nid = build_nid(hwnd, &state);
        // SAFETY: `nid` is fully initialized with valid hwnd and icon handles.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
        if added == 0 {
            // SAFETY: clear user data before destroying window and icon on failure.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DestroyWindow(hwnd);
                DestroyIcon(hicon);
            }
            return Err(NianovaError::Platform(format!(
                "Shell_NotifyIconW(NIM_ADD) failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let mut ver_nid = nid;
        // SAFETY: union field `uVersion` is valid for `NIM_SETVERSION` writes.
        unsafe {
            ver_nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &ver_nid);
        }

        Ok(Self { hwnd, state })
    }

    /// Decodes PNG bytes and creates a tray icon.
    pub fn from_png_bytes(tooltip: &str, png_bytes: &[u8]) -> Result<Self> {
        let decoded = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
            .map_err(|err| {
                NianovaError::InvalidInput(format!("failed to decode tray PNG: {err}"))
            })?;
        let rgba = decoded.into_rgba8();
        let (width, height) = rgba.dimensions();
        Self::from_rgba(tooltip, rgba.into_raw(), width, height)
    }

    /// Updates the hover tooltip for the tray icon.
    pub fn set_tooltip(&self, tooltip: &str) -> Result<()> {
        let mut nid = build_nid(self.hwnd, &self.state);
        write_sz_tip(&mut nid.szTip, tooltip);
        // SAFETY: `nid` references a live tray icon owned by `self.hwnd`.
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
        if ok == 0 {
            return Err(NianovaError::Platform(format!(
                "Shell_NotifyIconW(NIM_MODIFY tooltip) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut guard = self
            .state
            .tooltip
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = tooltip.to_owned();
        Ok(())
    }

    /// Returns the tray icon rectangle in physical pixels, if reported by the OS.
    pub fn rect(&self) -> Option<PhysRect> {
        tray_rect(self.hwnd, self.state.u_id)
    }

    /// Replaces the tray click forwarder for left/right/middle button-up events.
    pub fn set_event_handler(tx: Sender<TrayEvent>) {
        let mut guard = tray_sender_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(tx);
    }

    /// Registers a volume hot-plug callback invoked on `DBT_DEVICEARRIVAL` /
    /// `DBT_DEVICEREMOVECOMPLETE` for `DBT_DEVTYP_VOLUME` devices.
    pub fn set_device_change_handler(handler: Box<dyn Fn() + Send + Sync>) {
        let mut guard = device_change_slot()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(Arc::from(handler));
    }
}

impl Drop for TrayBackend {
    fn drop(&mut self) {
        // SAFETY: `self.hwnd` and `self.state.icon` were created by this instance on this
        // thread and are released exactly once. Clear GWLP_USERDATA first so the window
        // procedure never dereferences the Box during teardown.
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = self.state.u_id;
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);

            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            DestroyWindow(self.hwnd);
            DestroyIcon(self.state.icon);
        }
    }
}

fn tray_rect(hwnd: HWND, u_id: u32) -> Option<PhysRect> {
    // SAFETY: NOTIFYICONIDENTIFIER is plain FFI struct zero-initializable.
    let mut id: NOTIFYICONIDENTIFIER = unsafe { std::mem::zeroed() };
    id.cbSize = size_of::<NOTIFYICONIDENTIFIER>() as u32;
    id.hWnd = hwnd;
    id.uID = u_id;
    // SAFETY: RECT receives the icon bounds when Shell_NotifyIconGetRect succeeds.
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid stack addresses for the duration of the call.
    let hr = unsafe { Shell_NotifyIconGetRect(&id, &mut rc) };
    if hr != 0 {
        return None;
    }
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some(PhysRect {
        x: rc.left,
        y: rc.top,
        w,
        h,
    })
}

fn build_nid(hwnd: HWND, state: &TrayState) -> NOTIFYICONDATAW {
    // SAFETY: NOTIFYICONDATAW is plain FFI struct zero-initializable.
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = state.u_id;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = TRAY_CALLBACK_MSG;
    nid.hIcon = state.icon;
    let tooltip = state.tooltip.lock().unwrap_or_else(PoisonError::into_inner);
    write_sz_tip(&mut nid.szTip, &tooltip);
    nid
}

/// Fills `szTip` with UTF-16 without splitting surrogate pairs and always NUL-terminated.
fn write_sz_tip(sz_tip: &mut [u16; SZ_TIP_CAPACITY], tooltip: &str) {
    sz_tip.fill(0);
    let wide: Vec<u16> = tooltip
        .encode_utf16()
        .take_while(|&u| u != 0)
        .take(SZ_TIP_CAPACITY - 1)
        .collect();
    let mut len = wide.len();
    if len > 0 && (0xD800..=0xDBFF).contains(&wide[len - 1]) {
        len -= 1;
    }
    sz_tip[..len].copy_from_slice(&wide[..len]);
}

fn create_icon_from_rgba(rgba: &[u8], width: u32, height: u32) -> Result<HICON> {
    let expected = width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| {
            NianovaError::InvalidInput(format!("tray icon dimensions overflow: {width}x{height}"))
        })?;
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err(NianovaError::InvalidInput(format!(
            "invalid tray icon dimensions: {width}x{height}"
        )));
    }
    if rgba.len() != expected {
        return Err(NianovaError::InvalidInput(format!(
            "tray icon rgba length {} does not match {width}x{height} (expected {expected} bytes)",
            rgba.len()
        )));
    }

    // SAFETY: BITMAPINFO is plain FFI struct zero-initializable.
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width as i32;
    bmi.bmiHeader.biHeight = -(height as i32); // top-down DIB
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits: *mut c_void = ptr::null_mut();
    // SAFETY: `bmi` is a valid top-down 32bpp header; `bits` receives the pixel buffer pointer.
    let color_bmp = unsafe {
        CreateDIBSection(
            ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            ptr::null_mut(),
            0,
        )
    };
    if color_bmp.is_null() || bits.is_null() {
        if !color_bmp.is_null() {
            // SAFETY: color_bmp is a GDI bitmap handle owned locally.
            unsafe {
                DeleteObject(color_bmp.cast());
            }
        }
        return Err(NianovaError::Platform(format!(
            "CreateDIBSection failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    // Convert RGBA -> BGRA into the DIB pixel buffer (straight alpha preserved).
    // SAFETY: `bits` points to `width * height * 4` writable bytes allocated by CreateDIBSection.
    let dst = unsafe { slice::from_raw_parts_mut(bits.cast::<u8>(), expected) };
    let (src_px, _) = rgba.as_chunks::<4>();
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    for (src, d) in src_px.iter().zip(dst_px.iter_mut()) {
        d[0] = src[2];
        d[1] = src[1];
        d[2] = src[0];
        d[3] = src[3];
    }

    // SAFETY: creating a 1bpp monochrome mask bitmap (all zeroes = opaque).
    let mask_bmp = unsafe { CreateBitmap(width as i32, height as i32, 1, 1, ptr::null()) };
    if mask_bmp.is_null() {
        // SAFETY: release color DIB and return error; no bitmap handles leak.
        unsafe {
            DeleteObject(color_bmp.cast());
        }
        return Err(NianovaError::Platform(format!(
            "CreateBitmap mask failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    // SAFETY: ICONINFO is plain FFI struct zero-initializable.
    let mut icon_info: ICONINFO = unsafe { std::mem::zeroed() };
    icon_info.fIcon = 1;
    icon_info.xHotspot = 0;
    icon_info.yHotspot = 0;
    icon_info.hbmMask = mask_bmp;
    icon_info.hbmColor = color_bmp;
    // SAFETY: `icon_info` references valid bitmap handles.
    let hicon = unsafe { CreateIconIndirect(&icon_info) };

    // CreateIconIndirect copies the bitmap data; always release intermediate GDI objects.
    // SAFETY: color_bmp and mask_bmp are valid GDI objects owned locally.
    unsafe {
        DeleteObject(color_bmp.cast());
        DeleteObject(mask_bmp.cast());
    }

    if hicon.is_null() {
        return Err(NianovaError::Platform(format!(
            "CreateIconIndirect failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(hicon)
}

fn wide_nul(s: &str) -> Result<Vec<u16>> {
    if s.contains('\0') {
        return Err(NianovaError::InvalidInput(format!(
            "string contains embedded NUL: {s:?}"
        )));
    }
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

fn taskbar_created_message() -> u32 {
    *TASKBAR_CREATED_MSG.get_or_init(|| {
        let wide: Vec<u16> = "TaskbarCreated".encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        unsafe { RegisterWindowMessageW(wide.as_ptr()) }
    })
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        // SAFETY: for WM_CREATE `lparam` points to CREATESTRUCTW for the duration of the message.
        let cs = lparam as *const CREATESTRUCTW;
        if !cs.is_null() {
            // SAFETY: store caller-provided TrayState pointer in window user data.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
        }
        return 0;
    }

    // SAFETY: GWLP_USERDATA is either null or a live `&TrayState` owned by TrayBackend.
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
    let state_ref = || unsafe { state_ptr.as_ref() };

    let taskbar_msg = taskbar_created_message();
    if taskbar_msg != 0 && msg == taskbar_msg {
        if let Some(state) = state_ref() {
            let nid = build_nid(hwnd, state);
            // SAFETY: re-add icon to a freshly restarted Shell taskbar and re-apply version.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
                let mut ver_nid = nid;
                ver_nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &ver_nid);
            }
        }
        return 0;
    }

    match msg {
        TRAY_CALLBACK_MSG => {
            if let Some(state) = state_ref() {
                // Both version-0 and version-4 callbacks put the mouse message in low word of lParam.
                let event = (lparam as u32) & 0xFFFF;
                let button = match event {
                    WM_LBUTTONUP => Some(TrayMouseButton::Left),
                    WM_RBUTTONUP => Some(TrayMouseButton::Right),
                    WM_MBUTTONUP => Some(TrayMouseButton::Middle),
                    _ => None,
                };
                if let Some(button) = button {
                    let rect = tray_rect(hwnd, state.u_id);
                    let guard = tray_sender_slot()
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(tx) = guard.as_ref() {
                        let _ = tx.try_send(TrayEvent::Click { rect, button });
                    }
                }
            }
            return 0;
        }
        WM_DEVICECHANGE => {
            let event = wparam as u32;
            if (event == DBT_DEVICEARRIVAL || event == DBT_DEVICEREMOVECOMPLETE) && lparam != 0 {
                // SAFETY: for volume device notifications lParam points to DEV_BROADCAST_HDR.
                let hdr = lparam as *const DEV_BROADCAST_HDR;
                // SAFETY: `hdr` checked non-null and message guarantees lParam validity.
                let is_volume = unsafe { (*hdr).dbch_devicetype == DBT_DEVTYP_VOLUME };
                if is_volume {
                    let handler = device_change_slot()
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    if let Some(cb) = handler {
                        cb();
                    }
                }
            }
            // Fall through to DefWindowProcW for default WM_DEVICECHANGE handling.
        }
        WM_NCDESTROY => {
            // SAFETY: clear user data before window handle is destroyed.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
        }
        _ => {}
    }

    // SAFETY: standard default window procedure for unhandled messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
