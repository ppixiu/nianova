//! Windows Graphics Capture delivers a frozen frame for each physical display.

use std::collections::{BTreeMap, VecDeque};
use std::mem::size_of;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nianova_ext_sdk::capture::RegionScroll;
use nianova_ext_sdk::{
    CapturedRegionFrame, DetectedWindow, HostRegionCaptureSession, MAX_CAPTURE_PIXELS,
    NianovaError, Result, ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot,
    ScrollTargetStatus, WindowRegion, WindowRegionStage,
};
use rayon::prelude::*;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    E_NOINTERFACE, E_POINTER, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HMODULE, HWND, LPARAM,
    LUID, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_FLAG_DO_NOT_WAIT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmFlush, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAS_STILL_DRAWING, IDXGIAdapter1,
    IDXGIDevice, IDXGIFactory1, IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetLayeredWindowAttributes, GetPhysicalCursorPos, GetWindowDisplayAffinity, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, PostMessageW, WDA_EXCLUDEFROMCAPTURE,
    WM_MOUSEWHEEL, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WindowFromPoint,
};
use windows::core::{AgileReference, BOOL, IInspectable, Interface, factory};

use super::capture_color::{bgra8_to_rgba8, scrgb_fp16_to_srgb8};

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(4);
const REGION_READBACK_TIMEOUT: Duration = Duration::from_millis(180);
const REGION_POOL_FRAMES: i32 = 3;
const REGION_LAYOUT_INTERVAL: Duration = Duration::from_millis(500);
const REGION_PIXELS_PER_SECOND: u64 = 100_000_000;
const REGION_MIN_PERIOD_MICROS: u64 = 25_000;
const MAP_RETRY: Duration = Duration::from_millis(2);
const READBACK_TIMEOUT: Duration = Duration::from_secs(2);
const REFERENCE_WHITE_LEVEL: u32 = 1000;
const ADVANCED_COLOR_ENABLED: u32 = 1 << 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureColor {
    Sdr,
    AdvancedSdr,
    Hdr { sdr_white_level: u32 },
}

impl CaptureColor {
    fn formats(self) -> (DirectXPixelFormat, DXGI_FORMAT, usize) {
        match self {
            Self::Sdr => (
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                4,
            ),
            Self::AdvancedSdr | Self::Hdr { .. } => (
                DirectXPixelFormat::R16G16B16A16Float,
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                8,
            ),
        }
    }

    fn convert(self, mut bytes: Vec<u8>, bounds: ScreenRect) -> Result<Vec<u8>> {
        let white_level = match self {
            Self::Sdr => {
                bgra8_to_rgba8(&mut bytes);
                return Ok(bytes);
            }
            Self::AdvancedSdr => REFERENCE_WHITE_LEVEL,
            Self::Hdr { sdr_white_level } => sdr_white_level,
        };
        scrgb_fp16_to_srgb8(
            &bytes,
            bounds.width,
            bounds.height,
            bounds.width as usize * 8,
            white_level,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CaptureTarget {
    monitor: ScreenMonitor,
    color: CaptureColor,
}

fn win_error(context: &str, error: windows::core::Error) -> NianovaError {
    tracing::debug!(
        operation = context,
        hresult = error.code().0,
        "Windows capture API error"
    );
    NianovaError::Platform(format!("{context}：{error}"))
}

fn elapsed_ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

fn is_empty_frame_pool_error(err: &windows::core::Error) -> bool {
    // windows-core may map a successful HRESULT with a null frame to Error::empty().
    err.code().is_ok() || err.code() == E_POINTER
}

fn desktop_changed() -> NianovaError {
    NianovaError::Platform("显示配置已改变，请重试截图".into())
}

fn timed_out() -> NianovaError {
    NianovaError::Platform("等待 Windows 截图超时，请重试".into())
}

pub(super) struct ThreadDpi(DPI_AWARENESS_CONTEXT);

impl ThreadDpi {
    pub(super) fn enter() -> Result<Self> {
        // SAFETY: This changes only the current thread and the previous context is restored by Drop.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err(win_error(
                "无法获取物理屏幕坐标",
                windows::core::Error::from_thread(),
            ));
        }
        Ok(Self(previous))
    }
}

impl Drop for ThreadDpi {
    fn drop(&mut self) {
        // SAFETY: The context was obtained on this thread during construction.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

struct WinRtApartment;

impl WinRtApartment {
    fn enter() -> Result<Self> {
        // Keep one MTA reference for the process: closing a WGC pool does not wait for
        // all system workers to release their COM references. The capture thread still
        // balances each RoInitialize with RoUninitialize.
        static MTA: OnceLock<std::result::Result<(), windows::core::HRESULT>> = OnceLock::new();
        // SAFETY: COM creates the process-wide MTA reference without thread-owned data.
        let mta = MTA.get_or_init(|| {
            unsafe { CoIncrementMTAUsage() }
                .map(|_| ())
                .map_err(|err| err.code())
        });
        (*mta).map_err(|code| {
            win_error(
                "无法初始化屏幕采集 MTA",
                windows::core::Error::from_hresult(code),
            )
        })?;
        // SAFETY: This function runs on the capture worker and Drop balances each successful call.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .map_err(|err| win_error("无法初始化屏幕采集", err))?;
        Ok(Self)
    }
}

impl Drop for WinRtApartment {
    fn drop(&mut self) {
        // SAFETY: A successful initialization on the same thread is paired with this call.
        unsafe { RoUninitialize() };
    }
}

fn monitor_handles() -> Result<Vec<HMONITOR>> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        state: LPARAM,
    ) -> BOOL {
        // SAFETY: EnumDisplayMonitors invokes this callback synchronously with a live Vec pointer.
        let handles = unsafe { &mut *(state.0 as *mut Vec<HMONITOR>) };
        handles.push(monitor);
        true.into()
    }

    let mut handles = Vec::new();
    let state = LPARAM((&raw mut handles) as isize);
    // SAFETY: The callback borrows handles only during this call.
    unsafe { EnumDisplayMonitors(None, None, Some(collect), state) }
        .ok()
        .map_err(|err| win_error("无法枚举显示器", err))?;
    if handles.is_empty() {
        return Err(NianovaError::Platform("没有可截图的显示器".into()));
    }
    Ok(handles)
}

fn monitor_layout() -> Result<Vec<ScreenMonitor>> {
    let mut monitors = Vec::new();
    let mut total = 0;
    for handle in monitor_handles()? {
        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: cbSize and the pointer describe a writable MONITORINFOEXW; the header is first.
        unsafe { GetMonitorInfoW(handle, &raw mut info.monitorInfo) }
            .ok()
            .map_err(|err| win_error("无法读取显示器边界", err))?;
        let rect = info.monitorInfo.rcMonitor;
        let bounds = ScreenRect {
            x: rect.left,
            y: rect.top,
            width: rect.right.abs_diff(rect.left),
            height: rect.bottom.abs_diff(rect.top),
        };
        total += bounds.checked_capture_pixels()?;
        if total > MAX_CAPTURE_PIXELS {
            return Err(NianovaError::InvalidInput(
                "全部显示器超过截图像素上限".into(),
            ));
        }
        let (mut dpi, mut dpi_y) = (96, 96);
        // SAFETY: The monitor handle came from enumeration and both output values are writable.
        unsafe { GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) }
            .map_err(|err| win_error("无法读取显示器缩放", err))?;
        monitors.push(ScreenMonitor {
            id: handle.0 as usize as u64,
            bounds,
            dpi,
        });
    }
    monitors.sort_unstable_by_key(|monitor| monitor.id);
    Ok(monitors)
}

fn pointer_position() -> Result<ScreenPoint> {
    let mut point = POINT::default();
    // SAFETY: point is a writable stack value.
    unsafe { GetPhysicalCursorPos(&mut point) }
        .map_err(|err| win_error("无法读取屏幕指针位置", err))?;
    Ok(ScreenPoint {
        x: point.x,
        y: point.y,
    })
}

pub(crate) fn desktop_monitor_layout() -> Result<(Vec<ScreenMonitor>, ScreenPoint)> {
    let _dpi = ThreadDpi::enter()?;
    Ok((monitor_layout()?, pointer_position()?))
}

fn display_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>> {
    for _ in 0..3 {
        let (mut paths_count, mut modes_count) = (0, 0);
        // SAFETY: Both output counts are writable.
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths_count, &mut modes_count)
        };
        if status != ERROR_SUCCESS {
            return Err(win_error(
                "无法读取显示连接",
                windows::core::Error::from_hresult(status.to_hresult()),
            ));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); paths_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); modes_count as usize];
        // SAFETY: Both arrays are writable and sized according to the supplied counts.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut paths_count,
                paths.as_mut_ptr(),
                &mut modes_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != ERROR_SUCCESS {
            return Err(win_error(
                "无法查询活动显示连接",
                windows::core::Error::from_hresult(status.to_hresult()),
            ));
        }
        paths.truncate(paths_count as usize);
        return Ok(paths);
    }
    Err(desktop_changed())
}

fn named_display_paths(paths: &[DISPLAYCONFIG_PATH_INFO]) -> BTreeMap<[u16; 32], Vec<(LUID, u32)>> {
    let mut names: BTreeMap<[u16; 32], Vec<(LUID, u32)>> = BTreeMap::new();
    for path in paths {
        let source = path.sourceInfo;
        let target = path.targetInfo;
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: source.adapterId,
                id: source.id,
            },
            ..Default::default()
        };
        // SAFETY: The request header is the first member of a correctly sized source-name packet.
        if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0 {
            names
                .entry(name.viewGdiDeviceName)
                .or_default()
                .push((target.adapterId, target.id));
        }
    }
    names
}

fn color_mode(hdr: bool, connections: &[(LUID, u32)]) -> Result<CaptureColor> {
    if hdr {
        let mut white_level = None;
        for &(adapter, id) in connections {
            let mut info = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: adapter,
                    id,
                },
                ..Default::default()
            };
            // SAFETY: The packet's discriminator and size match the writable SDR white-level value.
            if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != 0
                || info.SDRWhiteLevel == 0
                || white_level.is_some_and(|existing| existing != info.SDRWhiteLevel)
            {
                return Err(NianovaError::Platform(
                    "无法确定 HDR 显示器的 SDR 白电平，请重试".into(),
                ));
            }
            white_level = Some(info.SDRWhiteLevel);
        }
        return white_level
            .map(|sdr_white_level| CaptureColor::Hdr { sdr_white_level })
            .ok_or_else(|| NianovaError::Platform("找不到 HDR 显示器的活动连接，请重试".into()));
    }

    // Unknown advanced-color state also takes the float path to avoid clipping WCG pixels.
    if connections.is_empty()
        || connections.iter().any(|&(adapter, id)| {
            let mut info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                    adapterId: adapter,
                    id,
                },
                ..Default::default()
            };
            // SAFETY: The request matches info's writable layout; value is its u32 bitfield view.
            unsafe {
                DisplayConfigGetDeviceInfo(&mut info.header) != 0
                    || info.Anonymous.value & ADVANCED_COLOR_ENABLED != 0
            }
        })
    {
        Ok(CaptureColor::AdvancedSdr)
    } else {
        Ok(CaptureColor::Sdr)
    }
}

fn capture_targets(monitors: &[ScreenMonitor]) -> Result<Vec<(CaptureTarget, IDXGIAdapter1)>> {
    let names = named_display_paths(&display_paths()?);
    // SAFETY: The factory type is the known DXGI COM interface requested by the function.
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|err| win_error("无法初始化显示适配器", err))?;
    let mut targets = BTreeMap::new();
    for index in 0.. {
        // SAFETY: The factory is live and the index is checked by DXGI.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(err) => return Err(win_error("无法枚举显示适配器", err)),
        };
        for output_index in 0.. {
            // SAFETY: The adapter is live and the output index is checked by DXGI.
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => return Err(win_error("无法枚举显示输出", err)),
            };
            let output = output
                .cast::<IDXGIOutput6>()
                .map_err(|err| win_error("无法查询显示输出色彩模式", err))?;
            // SAFETY: output is an authenticated IDXGIOutput6 interface.
            let desc =
                unsafe { output.GetDesc1() }.map_err(|err| win_error("无法读取显示输出", err))?;
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let id = desc.Monitor.0 as usize as u64;
            if let Some(&monitor) = monitors.iter().find(|monitor| monitor.id == id) {
                let connections = names.get(&desc.DeviceName).map_or(&[][..], Vec::as_slice);
                let color = color_mode(
                    desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                    connections,
                )?;
                if targets
                    .insert(id, (CaptureTarget { monitor, color }, adapter.clone()))
                    .is_some()
                {
                    return Err(desktop_changed());
                }
            }
        }
    }
    if targets.len() != monitors.len() {
        return Err(desktop_changed());
    }
    Ok(targets.into_values().collect())
}

fn validate_unchanged_targets(start: &[CaptureTarget], current: &[CaptureTarget]) -> Result<()> {
    if start != current {
        return Err(desktop_changed());
    }
    Ok(())
}

fn detected_windows(monitors: &[ScreenMonitor]) -> Vec<DetectedWindow> {
    struct Enumeration<'a> {
        monitors: &'a [ScreenMonitor],
        windows: Vec<DetectedWindow>,
    }

    unsafe extern "system" fn collect(hwnd: HWND, state: LPARAM) -> BOOL {
        // SAFETY: EnumWindows calls synchronously with the live, exclusive state pointer.
        let state = unsafe { &mut *(state.0 as *mut Enumeration<'_>) };
        if let Some(bounds) = visible_window_bounds(hwnd, state.monitors)
            && !state.windows.iter().any(|window| window.bounds == bounds)
        {
            state
                .windows
                .push(DetectedWindow::with_id(hwnd.0 as usize as u64, bounds));
        }
        true.into()
    }

    let mut state = Enumeration {
        monitors,
        windows: Vec::new(),
    };
    let param = LPARAM((&raw mut state) as isize);
    // SAFETY: The callback exclusively borrows state for the duration of this call.
    if unsafe { EnumWindows(Some(collect), param) }.is_err() {
        // Window detection is optional, and a partial list could miss the topmost hit.
        return Vec::new();
    }
    state.windows
}

pub(crate) fn detect_window_regions(
    window_id: u64,
    window_bounds: ScreenRect,
) -> Result<Vec<ScreenRect>> {
    super::window_regions::detect_window_regions(window_id, window_bounds)
}

pub(crate) fn probe_window_regions(
    window_id: u64,
    window_bounds: ScreenRect,
    point: ScreenPoint,
    stage: WindowRegionStage,
) -> Result<Vec<WindowRegion>> {
    super::window_regions::probe_window_regions(window_id, window_bounds, point, stage)
}

pub(super) fn visible_window_rect(hwnd: HWND, for_snapshot: bool) -> Option<RECT> {
    // SAFETY: hwnd is supplied by EnumWindows. Queries tolerate windows disappearing
    // during enumeration. All output pointers refer to correctly typed stack storage.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        let mut affinity = 0;
        if GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok()
            && affinity & WDA_EXCLUDEFROMCAPTURE.0 != 0
            && (for_snapshot
                || window_identity(hwnd).1
                    == windows_sys::Win32::System::Threading::GetCurrentProcessId())
        {
            return None;
        }

        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let transparent_tool = WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0;
        if for_snapshot && style & transparent_tool == transparent_tool {
            return None;
        }
        if style & WS_EX_LAYERED.0 != 0 {
            let mut alpha = 0;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
            if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
                && flags.0 & LWA_ALPHA.0 != 0
                && alpha == 0
            {
                return None;
            }
        }

        let mut class_name = [0u16; 256];
        let len = GetClassNameW(hwnd, &mut class_name);
        if len > 0 {
            let class_name = &class_name[..len as usize];
            let is_class = |name: &str| class_name.iter().copied().eq(name.encode_utf16());
            if is_class("Progman")
                || is_class("WorkerW")
                || (is_class("Nianova.CaptureOutline")
                    && window_identity(hwnd).1
                        == windows_sys::Win32::System::Threading::GetCurrentProcessId())
            {
                return None;
            }
        }

        let mut rect = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            GetWindowRect(hwnd, &mut rect).ok()?;
        }
        Some(rect)
    }
}

fn visible_window_bounds(hwnd: HWND, monitors: &[ScreenMonitor]) -> Option<ScreenRect> {
    let rect = visible_window_rect(hwnd, true)?;
    // SAFETY: The read-only queries tolerate a stale handle.
    let monitors = if unsafe { IsZoomed(hwnd).as_bool() } {
        // Maximized windows can report resize borders extending onto a neighbor.
        let id = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) }.0 as usize as u64;
        monitors
            .iter()
            .find(|monitor| monitor.id == id)
            .map_or(monitors, std::slice::from_ref)
    } else {
        monitors
    };
    clip_window_bounds(rect, monitors)
}

fn clip_window_bounds(rect: RECT, monitors: &[ScreenMonitor]) -> Option<ScreenRect> {
    // Keep the bounding rectangle of the real monitor intersections for spanning windows.
    let clipped = monitors
        .iter()
        .map(|monitor| {
            let bounds = monitor.bounds;
            RECT {
                left: rect.left.max(bounds.x),
                top: rect.top.max(bounds.y),
                right: rect.right.min(bounds.x + bounds.width as i32),
                bottom: rect.bottom.min(bounds.y + bounds.height as i32),
            }
        })
        .filter(|part| part.left < part.right && part.top < part.bottom)
        .reduce(|a, b| RECT {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        })?;
    let bounds = ScreenRect {
        x: clipped.left,
        y: clipped.top,
        width: clipped.right.abs_diff(clipped.left),
        height: clipped.bottom.abs_diff(clipped.top),
    };
    if bounds.width < 8 || bounds.height < 8 {
        return None;
    }
    bounds.checked_capture_pixels().ok()?;
    Some(bounds)
}

fn finish_capture(
    monitors: &[ScreenMonitor],
    frames: Vec<ScreenFrame>,
    cursor: ScreenPoint,
    windows: Vec<DetectedWindow>,
) -> Result<ScreenSnapshot> {
    if !frames
        .iter()
        .map(ScreenFrame::monitor)
        .eq(monitors.iter().copied())
    {
        return Err(desktop_changed());
    }
    ScreenSnapshot::with_windows(frames, cursor, windows)
}

struct CaptureDevice {
    native: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: AgileReference<IDirect3DDevice>,
}

impl CaptureDevice {
    fn new(adapter: &IDXGIAdapter1) -> Result<Self> {
        let (mut native, mut context) = (None, None);
        // SAFETY: The chosen adapter and D3D11 SDK version are valid, and the two output
        // pointers refer to initialized storage for the returned COM interfaces.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut native),
                None,
                Some(&mut context),
            )
        }
        .map_err(|err| win_error("无法建立截图 D3D11 设备", err))?;
        let native =
            native.ok_or_else(|| NianovaError::Platform("未取得截图 D3D11 设备".into()))?;
        let context =
            context.ok_or_else(|| NianovaError::Platform("未取得截图 D3D11 上下文".into()))?;
        let multithread: ID3D11Multithread = context
            .cast()
            .map_err(|err| win_error("无法设置 D3D11 线程保护", err))?;
        // SAFETY: The interface was obtained from the capture device. Protection coordinates
        // the WGC pool's producer with the readback context.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let dxgi: IDXGIDevice = native
            .cast()
            .map_err(|err| win_error("无法读取截图 DXGI 设备", err))?;
        // SAFETY: dxgi is the live DXGI interface for the capture device.
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .map_err(|err| win_error("无法建立截图 WinRT 设备", err))?;
        let winrt: IDirect3DDevice = inspectable
            .cast()
            .map_err(|err| win_error("无法读取截图 WinRT 设备", err))?;
        let winrt =
            AgileReference::new(&winrt).map_err(|err| win_error("无法共享截图 WinRT 设备", err))?;
        Ok(Self {
            native,
            context,
            winrt,
        })
    }

    fn create_staging(&self, bounds: ScreenRect, color: CaptureColor) -> Result<ID3D11Texture2D> {
        let (_, format, _) = color.formats();
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: bounds.width,
            Height: bounds.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        // SAFETY: The staging description is initialized and restricted to a checked monitor's
        // dimensions and the exact source texture format; staging is a writable output.
        unsafe {
            self.native
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
        }
        .map_err(|err| win_error("无法建立截图读回纹理", err))?;
        staging.ok_or_else(|| NianovaError::Platform("未取得截图读回纹理".into()))
    }

    fn copy_pixels(
        &self,
        frame: &Direct3D11CaptureFrame,
        target: CaptureTarget,
        region: ScreenRect,
        staging: &ID3D11Texture2D,
    ) -> Result<()> {
        let bounds = target.monitor.bounds;
        let size = frame
            .ContentSize()
            .map_err(|err| win_error("无法读取截图尺寸", err))?;
        if u32::try_from(size.Width).ok() != Some(bounds.width)
            || u32::try_from(size.Height).ok() != Some(bounds.height)
        {
            return Err(desktop_changed());
        }
        let surface = frame
            .Surface()
            .map_err(|err| win_error("无法读取截图表面", err))?;
        // The pool owns the frame surface. Keep the COM references local to the copy;
        // FrameLease checks the buffer back in after readback.
        let interop: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|err| win_error("无法读取截图 DXGI 表面", err))?;
        // SAFETY: The surface implements this COM bridge and exposes a D3D11 texture.
        let texture: ID3D11Texture2D =
            unsafe { interop.GetInterface() }.map_err(|err| win_error("无法读取截图纹理", err))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: desc is initialized and writable and texture lives for this call.
        unsafe { texture.GetDesc(&mut desc) };
        let (_, format, _) = target.color.formats();
        if desc.Format != format
            || desc.Width != bounds.width
            || desc.Height != bounds.height
            || desc.ArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
        {
            return Err(NianovaError::Platform(
                "截图纹理格式或尺寸与显示器不符，请重试".into(),
            ));
        }
        let left = (i64::from(region.x) - i64::from(bounds.x)) as u32;
        let top = (i64::from(region.y) - i64::from(bounds.y)) as u32;
        let source = D3D11_BOX {
            left,
            top,
            front: 0,
            right: left + region.width,
            bottom: top + region.height,
            back: 1,
        };
        // SAFETY: The region is contained in the source monitor. Both textures
        // are on this device and the staging texture exactly fits the region.
        unsafe {
            if region == bounds {
                self.context.CopyResource(staging, &texture);
            } else {
                self.context
                    .CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, 0, Some(&source));
            }
        }
        Ok(())
    }

    fn flush(&self) {
        // SAFETY: The context is live and used from the capture worker.
        // Submit copies before polling Map with DO_NOT_WAIT.
        unsafe { self.context.Flush() };
    }

    fn read_staging(
        &self,
        staging: &ID3D11Texture2D,
        region: ScreenRect,
        color: CaptureColor,
        deadline: Instant,
        is_current: impl Fn() -> bool,
    ) -> Result<Option<Vec<u8>>> {
        let Some(mapped) = self.map_texture(staging, deadline, is_current)? else {
            return Ok(None);
        };
        let (_, _, pixel_bytes) = color.formats();
        let row_bytes = region.width as usize * pixel_bytes;
        let row_pitch = mapped.data.RowPitch as usize;
        let Some(len) = row_pitch
            .checked_mul(region.height as usize - 1)
            .and_then(|offset| offset.checked_add(row_bytes))
            .filter(|len| *len <= isize::MAX as usize && row_pitch >= row_bytes)
        else {
            return Err(NianovaError::Platform("截图读回纹理步幅无效".into()));
        };
        if mapped.data.pData.is_null() {
            return Err(NianovaError::Platform("截图读回纹理映射为空".into()));
        }
        // SAFETY: Map succeeded for the staging texture. Len ends at the last real pixel,
        // and the mapped storage remains readable until the MappedTexture guard drops.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.data.pData.cast::<u8>(), len) };
        let mut packed = Vec::with_capacity(row_bytes * region.height as usize);
        if row_pitch == row_bytes {
            packed.extend_from_slice(bytes);
        } else {
            for row in bytes.chunks(row_pitch) {
                packed.extend_from_slice(&row[..row_bytes]);
            }
        }
        Ok(Some(packed))
    }

    fn map_texture<'a>(
        &'a self,
        texture: &'a ID3D11Texture2D,
        deadline: Instant,
        is_current: impl Fn() -> bool,
    ) -> Result<Option<MappedTexture<'a>>> {
        let mut data = D3D11_MAPPED_SUBRESOURCE::default();
        loop {
            if !is_current() {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            // SAFETY: texture is a staging resource of this context and data is writable.
            // DO_NOT_WAIT bounds the readback wait if the GPU has not completed the copy.
            let result = unsafe {
                self.context.Map(
                    texture,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut data),
                )
            };
            match result {
                Ok(()) => {
                    return Ok(Some(MappedTexture {
                        context: &self.context,
                        texture,
                        data,
                    }));
                }
                Err(err) if err.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                    std::thread::sleep(MAP_RETRY)
                }
                Err(err) => return Err(win_error("无法映射截图读回纹理", err)),
            }
        }
    }
}

impl Drop for CaptureDevice {
    fn drop(&mut self) {
        // The last owner releases the wrapper after all sessions on this device
        // have closed their frames and pools.
        log_capture_release(
            "device",
            self.winrt.resolve().and_then(|device| device.Close()),
        );
        // SAFETY: This immediate context belongs to the request's capture device.
        // No capture is using it. Flush deferred destruction after releasing the textures.
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

struct MappedTexture<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
    data: D3D11_MAPPED_SUBRESOURCE,
}

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        // SAFETY: This guard is created only after mapping subresource zero on this context.
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

struct FrameLease(Direct3D11CaptureFrame);

impl Drop for FrameLease {
    fn drop(&mut self) {
        log_capture_release("frame", self.0.Close());
    }
}

fn log_capture_release(operation: &'static str, result: windows::core::Result<()>) {
    if let Err(error) = result {
        tracing::debug!(
            operation,
            hresult = error.code().0,
            "Windows capture release failed"
        );
    }
}

enum FrameDelivery {
    First,
    Continuous {
        wake: SyncSender<()>,
        period: Duration,
    },
}

type FrozenFrame = windows::core::Result<(FrameLease, Instant)>;

#[derive(Default)]
struct FrameCallbackState {
    closed: bool,
    first_taken: bool,
}

struct PendingCapture {
    pool: Direct3D11CaptureFramePool,
    session: Option<GraphicsCaptureSession>,
    token: Option<i64>,
    ready: Option<Receiver<FrozenFrame>>,
    mailbox: Option<Arc<Mutex<Option<FrozenFrame>>>>,
    callback: Arc<Mutex<FrameCallbackState>>,
    buffers: i32,
    device: Arc<CaptureDevice>,
    target: CaptureTarget,
}

impl PendingCapture {
    fn prepare(
        target: CaptureTarget,
        device: Arc<CaptureDevice>,
        interop: &IGraphicsCaptureItemInterop,
        delivery: FrameDelivery,
    ) -> Result<Self> {
        let handle = HMONITOR(target.monitor.id as usize as *mut _);
        // SAFETY: HMONITOR was enumerated for this layout, and WGC validates disappearing handles.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(handle) }
            .map_err(|err| win_error("无法打开显示器截图会话", err))?;
        let size = item
            .Size()
            .map_err(|err| win_error("无法查询截图会话尺寸", err))?;
        if u32::try_from(size.Width).ok() != Some(target.monitor.bounds.width)
            || u32::try_from(size.Height).ok() != Some(target.monitor.bounds.height)
        {
            return Err(desktop_changed());
        }
        let (pixel_format, _, _) = target.color.formats();
        let buffers = match &delivery {
            FrameDelivery::First => 1,
            FrameDelivery::Continuous { .. } => REGION_POOL_FRAMES,
        };
        let winrt = device
            .winrt
            .resolve()
            .map_err(|err| win_error("无法读取当前线程的截图 WinRT 设备", err))?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt, pixel_format, buffers, size)
                .map_err(|err| win_error("无法创建截图帧池", err))?;
        let callback = Arc::new(Mutex::new(FrameCallbackState::default()));
        let mut capture = Self {
            pool,
            ready: None,
            mailbox: None,
            callback: Arc::clone(&callback),
            buffers,
            device,
            target,
            session: None,
            token: None,
        };
        let (event, period) = match delivery {
            FrameDelivery::First => {
                let (notify, ready) = sync_channel(1);
                capture.ready = Some(ready);
                let event = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                    move |pool, _| {
                        let mut state = callback.lock().unwrap_or_else(|err| err.into_inner());
                        if !state.closed && !state.first_taken {
                            // Acquire the frozen frame at the producer so reading other monitors
                            // cannot shift the moment represented by this frame.
                            let frame = pool
                                .ok()
                                .and_then(Direct3D11CaptureFramePool::TryGetNextFrame);
                            if !matches!(&frame, Err(err) if is_empty_frame_pool_error(err)) {
                                state.first_taken = true;
                                let _ = notify.try_send(
                                    frame.map(|frame| (FrameLease(frame), Instant::now())),
                                );
                            }
                        }
                        Ok(())
                    },
                );
                (event, None)
            }
            FrameDelivery::Continuous { wake, period } => {
                let mailbox = Arc::new(Mutex::new(None));
                capture.mailbox = Some(Arc::clone(&mailbox));
                let event = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                    move |pool, _| {
                        let state = callback.lock().unwrap_or_else(|err| err.into_inner());
                        if state.closed {
                            return Ok(());
                        }
                        let retired = {
                            let mut slot = mailbox.lock().unwrap_or_else(|err| err.into_inner());
                            if matches!(*slot, Some(Err(_))) {
                                return Ok(());
                            }
                            let frame = pool
                                .ok()
                                .and_then(Direct3D11CaptureFramePool::TryGetNextFrame);
                            if matches!(&frame, Err(err) if is_empty_frame_pool_error(err)) {
                                return Ok(());
                            }
                            // Keep the newest native frame even while the worker is converting.
                            slot.replace(frame.map(|frame| (FrameLease(frame), Instant::now())))
                        };
                        drop(retired);
                        drop(state);
                        let _ = wake.try_send(());
                        Ok(())
                    },
                );
                (event, Some(period))
            }
        };
        capture.token = Some(
            capture
                .pool
                .FrameArrived(&event)
                .map_err(|err| win_error("无法订阅截图帧", err))?,
        );
        let session = capture
            .pool
            .CreateCaptureSession(&item)
            .map_err(|err| win_error("无法创建截图会话", err))?;
        capture.session = Some(session);
        let session = capture.session.as_ref().expect("session was stored above");
        if let Err(err) = session.SetIsCursorCaptureEnabled(false)
            && err.code() != E_NOINTERFACE
        {
            return Err(win_error("无法切换截图指针选项", err));
        }
        // Best-effort hide Windows 11's yellow WGC capture border; ignored on older Windows builds.
        let _ = session.SetIsBorderRequired(false);
        if let Some(period) = period {
            // Older Windows versions still use the worker's own cadence.
            let _ = session.SetMinUpdateInterval(TimeSpan {
                Duration: (period.as_nanos() / 100) as i64,
            });
        }
        Ok(capture)
    }

    fn start(&self) -> Result<()> {
        self.session
            .as_ref()
            .expect("capture session was prepared")
            .StartCapture()
            .map_err(|err| win_error("无法开始 Windows 截图", err))
    }

    fn wait_first(&self, deadline: Instant) -> Result<(FrameLease, Instant)> {
        self.ready
            .as_ref()
            .expect("frozen capture has a frame receiver")
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| timed_out())?
            .map_err(|err| win_error("无法取得冻结截图帧", err))
    }
}

impl Drop for PendingCapture {
    fn drop(&mut self) {
        // Complete any callback that already checked out a frame. A callback
        // that enters during unsubscription will observe closed and leave the pool alone.
        self.callback
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .closed = true;
        if let Some(token) = self.token.take() {
            log_capture_release("frame event", self.pool.RemoveFrameArrived(token));
        }
        drop(self.ready.take());
        if let Some(mailbox) = self.mailbox.take() {
            let frame = mailbox.lock().unwrap_or_else(|err| err.into_inner()).take();
            drop(frame);
        }
        if let Some(session) = self.session.take() {
            log_capture_release("session", session.Close());
        }
        // Returning the last lease may have let WGC queue another frame. Stop the
        // producer first, then explicitly return any frames still available in the pool.
        let mut drained = 0;
        for _ in 0..self.buffers {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    drop(FrameLease(frame));
                    drained += 1;
                }
                Err(error) if is_empty_frame_pool_error(&error) => break,
                Err(error) => {
                    log_capture_release("pool drain", Err(error));
                    break;
                }
            }
        }
        tracing::debug!(
            pool_buffers = self.buffers,
            drained,
            "Windows capture pool drained"
        );
        log_capture_release("frame pool", self.pool.Close());
    }
}

#[derive(Default)]
struct RegionFrames {
    queue: VecDeque<CapturedRegionFrame>,
    error: Option<NianovaError>,
    stopped: bool,
    streaming: bool,
    generation: u64,
    fresh_after: Option<Instant>,
    cancelled: bool,
}

struct RegionSession {
    frames: Arc<(Mutex<RegionFrames>, Condvar)>,
    stop: Option<SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}

fn region_worker_stopped() -> NianovaError {
    NianovaError::Platform("区域截图采集线程已退出".into())
}

impl HostRegionCaptureSession for RegionSession {
    fn grab_frame(&mut self) -> Result<CapturedRegionFrame> {
        self.next_frame(CAPTURE_TIMEOUT)?.ok_or_else(timed_out)
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedRegionFrame>> {
        let (frames, changed) = &*self.frames;
        let frames = frames.lock().unwrap_or_else(|err| err.into_inner());
        let (mut frames, _) = changed
            .wait_timeout_while(frames, timeout, |frames| {
                frames.queue.is_empty() && !frames.stopped && frames.streaming
            })
            .unwrap_or_else(|err| err.into_inner());
        if let Some(frame) = frames.queue.pop_front() {
            return Ok(Some(frame));
        }
        if frames.stopped {
            return Err(frames.error.take().unwrap_or_else(region_worker_stopped));
        }
        Ok(None)
    }

    fn reset_stream(&mut self, streaming: bool) -> Result<()> {
        let mut frames = self.frames.0.lock().unwrap_or_else(|err| err.into_inner());
        frames.queue.clear();
        frames.streaming = streaming;
        frames.generation = frames.generation.wrapping_add(1);
        frames.fresh_after = Some(Instant::now());
        if let Some(wake) = &self.stop {
            let _ = wake.try_send(());
        }
        Ok(())
    }
}

impl RegionSession {
    fn cancel(&self) {
        let mut frames = self.frames.0.lock().unwrap_or_else(|err| err.into_inner());
        frames.cancelled = true;
        if let Some(wake) = &self.stop {
            let _ = wake.try_send(());
        }
    }
}

impl Drop for RegionSession {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) fn start_region_session(
    monitor_id: u64,
    region: ScreenRect,
) -> Result<Box<dyn HostRegionCaptureSession>> {
    let pixels = region.checked_capture_pixels()?;
    let period = Duration::from_micros(
        (pixels as u64 * 1_000_000)
            .div_ceil(REGION_PIXELS_PER_SECOND)
            .max(REGION_MIN_PERIOD_MICROS),
    );
    let frames = Arc::new((
        Mutex::new(RegionFrames {
            streaming: true,
            ..RegionFrames::default()
        }),
        Condvar::new(),
    ));
    let output = Arc::clone(&frames);
    let (wake, woken) = sync_channel::<()>(1);
    let worker_wake = wake.clone();
    let (started, ready) = sync_channel::<Result<()>>(1);
    let worker = std::thread::Builder::new()
        .name("nianova-wgc-region".into())
        .spawn(move || {
            let initializing = Instant::now();
            let setup = (|| {
                let dpi = ThreadDpi::enter()?;
                let apartment = WinRtApartment::enter()?;
                let mut capture = RegionCapture::prepare(monitor_id, region, worker_wake, period)?;
                flush_compositor()?;
                if output
                    .0
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .cancelled
                {
                    return Err(region_worker_stopped());
                }
                capture.started_at = Instant::now();
                capture.capture.start()?;
                Ok((dpi, apartment, capture))
            })();
            let (_dpi, _apartment, mut capture) = match setup {
                Ok(setup) => setup,
                Err(error) => {
                    tracing::warn!(
                        mode = "region",
                        stage = "initialization",
                        elapsed_ms = elapsed_ms(initializing.elapsed()),
                        "Windows capture failed"
                    );
                    let _ = started.send(Err(error));
                    return;
                }
            };
            if started.send(Ok(())).is_err() {
                return;
            }
            let result = capture.run(&output, &woken, period, initializing);
            drop(capture);
            let (frames, changed) = &*output;
            let mut frames = frames.lock().unwrap_or_else(|err| err.into_inner());
            frames.queue.clear();
            frames.error = result.err();
            frames.stopped = true;
            changed.notify_all();
        })
        .map_err(|err| NianovaError::Platform(format!("无法启动区域截图采集线程：{err}")))?;
    let mut session = RegionSession {
        frames,
        stop: Some(wake),
        worker: Some(worker),
    };
    match ready.recv_timeout(CAPTURE_TIMEOUT) {
        Ok(result) => result?,
        Err(RecvTimeoutError::Disconnected) => return Err(region_worker_stopped()),
        Err(RecvTimeoutError::Timeout) => {
            // A blocking driver call can outlive the startup deadline. Let the
            // worker release its own resources once the call returns.
            drop(session.worker.take());
            tracing::warn!(
                mode = "region",
                stage = "initialization",
                "Windows capture startup timed out"
            );
            return Err(timed_out());
        }
    }
    Ok(Box::new(session))
}

// WGC's SystemRelativeTime uses QPC in 100 ns units. Map it to Instant
// so waiting in the GPU pool never makes a pre-scroll frame look fresh.
windows::core::link!("kernel32.dll" "system" fn QueryPerformanceCounter(value: *mut i64) -> BOOL);
windows::core::link!("kernel32.dll" "system" fn QueryPerformanceFrequency(value: *mut i64) -> BOOL);

struct FrameClock {
    system_time: i128,
    anchor: Instant,
}

impl FrameClock {
    fn new() -> Result<Self> {
        let mut frequency = 0;
        // SAFETY: frequency is writable for the entire native call.
        if !unsafe { QueryPerformanceFrequency(&mut frequency) }.as_bool() || frequency <= 0 {
            return Err(NianovaError::Platform("无法读取截图时钟频率".into()));
        }
        let mut ticks = 0;
        let before = Instant::now();
        // SAFETY: ticks is writable for the entire native call.
        if !unsafe { QueryPerformanceCounter(&mut ticks) }.as_bool() {
            return Err(NianovaError::Platform("无法读取截图时钟".into()));
        }
        Ok(Self {
            system_time: i128::from(ticks) * 10_000_000 / i128::from(frequency),
            anchor: before + before.elapsed() / 2,
        })
    }

    fn capture_time(&self, frame_time: i64) -> Result<Instant> {
        let invalid = || NianovaError::Platform("区域截图时间超出有效范围".into());
        let delta = i128::from(frame_time) - self.system_time;
        let nanos = u64::try_from(delta.abs() * 100).map_err(|_| invalid())?;
        let offset = Duration::from_nanos(nanos);
        if delta < 0 {
            self.anchor.checked_sub(offset)
        } else {
            self.anchor.checked_add(offset)
        }
        .ok_or_else(invalid)
    }
}

fn region_fits_monitor(region: ScreenRect, bounds: ScreenRect) -> bool {
    let fits = |origin: i32, size: u32, screen_origin: i32, screen_size: u32| {
        origin >= screen_origin
            && i64::from(origin) + i64::from(size)
                <= i64::from(screen_origin) + i64::from(screen_size)
    };
    fits(region.x, region.width, bounds.x, bounds.width)
        && fits(region.y, region.height, bounds.y, bounds.height)
}

struct RegionCapture {
    staging: ID3D11Texture2D,
    capture: PendingCapture,
    region: ScreenRect,
    last_system_time: Option<i64>,
    clock: FrameClock,
    started_at: Instant,
}

#[derive(Default)]
struct RegionTiming {
    delivered: u64,
    replaced: u64,
    timestamp_clamps: u64,
    max_timestamp_clamp: Duration,
    first_frame_wait: Option<Duration>,
    max_pool_wait: Duration,
    max_worker_wait: Duration,
    max_readback: Duration,
    max_conversion: Duration,
}

impl RegionCapture {
    fn prepare(
        monitor_id: u64,
        region: ScreenRect,
        wake: SyncSender<()>,
        period: Duration,
    ) -> Result<Self> {
        let monitors = monitor_layout()?;
        let monitor = monitors
            .into_iter()
            .find(|monitor| monitor.id == monitor_id)
            .ok_or_else(desktop_changed)?;
        if !region_fits_monitor(region, monitor.bounds) {
            return Err(NianovaError::InvalidInput(
                "区域必须完全位于指定显示器内".into(),
            ));
        }
        let (target, adapter) = capture_targets(&[monitor])?
            .into_iter()
            .next()
            .ok_or_else(desktop_changed)?;
        let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()
            .map_err(|err| win_error("无法初始化 Windows 显示器截图接口", err))?;
        let device = Arc::new(CaptureDevice::new(&adapter)?);
        let staging = device.create_staging(region, target.color)?;
        let capture = PendingCapture::prepare(
            target,
            device,
            &interop,
            FrameDelivery::Continuous { wake, period },
        )?;
        Ok(Self {
            capture,
            staging,
            region,
            last_system_time: None,
            clock: FrameClock::new()?,
            started_at: Instant::now(),
        })
    }

    fn run(
        &mut self,
        output: &(Mutex<RegionFrames>, Condvar),
        wake: &Receiver<()>,
        period: Duration,
        initializing: Instant,
    ) -> Result<()> {
        let (frames, changed) = output;
        let mut timing = RegionTiming::default();
        let mut stage = "frame_pool";
        let mut generation = 0;
        let mut pending = true;
        let mut next_read = self.started_at;
        let mut next_layout_check = self.started_at + REGION_LAYOUT_INTERVAL;
        let result = (|| {
            loop {
                let (epoch, streaming, fresh_after, cancelled) = {
                    let state = frames.lock().unwrap_or_else(|err| err.into_inner());
                    (
                        state.generation,
                        state.streaming,
                        state.fresh_after,
                        state.cancelled,
                    )
                };
                if cancelled {
                    return Ok(());
                }
                let now = Instant::now();
                if now >= next_layout_check {
                    stage = "layout_validation";
                    self.check_monitor()?;
                    next_layout_check = now + REGION_LAYOUT_INTERVAL;
                }
                if epoch != generation {
                    pending = true;
                    generation = epoch;
                    next_read = now;
                }
                if pending && now >= next_read {
                    pending = false;
                    next_read = now + period;
                    let is_current = || {
                        let state = frames.lock().unwrap_or_else(|err| err.into_inner());
                        !state.cancelled && state.streaming && state.generation == epoch
                    };
                    stage = "frame_pool";
                    if let Some(frame) =
                        self.read_next(streaming, fresh_after, is_current, &mut stage, &mut timing)?
                    {
                        let mut state = frames.lock().unwrap_or_else(|err| err.into_inner());
                        if !state.cancelled && state.streaming && state.generation == epoch {
                            if timing.delivered == 0 {
                                tracing::info!(
                                    mode = "region",
                                    fp16 = self.capture.target.color != CaptureColor::Sdr,
                                    initialization_ms =
                                        elapsed_ms(self.started_at.duration_since(initializing)),
                                    first_frame_ms =
                                        elapsed_ms(timing.first_frame_wait.unwrap_or_default()),
                                    first_delivery_ms = elapsed_ms(self.started_at.elapsed()),
                                    pool_wait_ms = elapsed_ms(timing.max_pool_wait),
                                    worker_wait_ms = elapsed_ms(timing.max_worker_wait),
                                    readback_ms = elapsed_ms(timing.max_readback),
                                    conversion_ms = elapsed_ms(timing.max_conversion),
                                    "Windows capture delivered its first region frame"
                                );
                            }
                            timing.delivered += 1;
                            timing.replaced += state.queue.len() as u64;
                            state.queue.clear();
                            state.queue.push_back(frame);
                            changed.notify_one();
                        }
                    }
                    continue;
                }
                let deadline = if pending {
                    next_layout_check.min(next_read)
                } else {
                    next_layout_check
                };
                match wake.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(()) => pending = true,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
        })();
        tracing::info!(
            mode = "region",
            initialization_ms = elapsed_ms(self.started_at.duration_since(initializing)),
            delivered_frames = timing.delivered,
            replaced_frames = timing.replaced,
            timestamp_clamps = timing.timestamp_clamps,
            max_timestamp_clamp_us = timing.max_timestamp_clamp.as_micros() as u64,
            max_pool_wait_ms = elapsed_ms(timing.max_pool_wait),
            max_worker_wait_ms = elapsed_ms(timing.max_worker_wait),
            max_readback_ms = elapsed_ms(timing.max_readback),
            max_conversion_ms = elapsed_ms(timing.max_conversion),
            total_ms = elapsed_ms(initializing.elapsed()),
            "Windows region capture stopped"
        );
        if result.is_err() {
            tracing::warn!(mode = "region", stage, "Windows capture failed");
        }
        result
    }

    fn check_monitor(&self) -> Result<()> {
        let monitor = self.capture.target.monitor;
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: info is writable and the monitor handle was obtained from the desktop layout.
        let found = unsafe { GetMonitorInfoW(HMONITOR(monitor.id as usize as *mut _), &mut info) };
        let bounds = monitor.bounds;
        let rect = info.rcMonitor;
        if !found.as_bool()
            || (rect.left, rect.top, rect.right, rect.bottom)
                != (
                    bounds.x,
                    bounds.y,
                    bounds.x + bounds.width as i32,
                    bounds.y + bounds.height as i32,
                )
        {
            return Err(desktop_changed());
        }

        Ok(())
    }

    fn read_next(
        &mut self,
        streaming: bool,
        fresh_after: Option<Instant>,
        is_current: impl Fn() -> bool,
        stage: &mut &'static str,
        timing: &mut RegionTiming,
    ) -> Result<Option<CapturedRegionFrame>> {
        let latest = self
            .capture
            .mailbox
            .as_ref()
            .expect("region capture has a frame mailbox")
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        let Some(latest) = latest else {
            return Ok(None);
        };
        let (frame, acquired_at) = latest.map_err(|err| win_error("无法取得区域截图帧", err))?;
        if !streaming || !is_current() {
            return Ok(None);
        }
        let system_time = frame
            .0
            .SystemRelativeTime()
            .map_err(|err| win_error("无法读取区域截图帧时间", err))?
            .Duration;
        if self
            .last_system_time
            .is_some_and(|last| system_time <= last)
        {
            return Ok(None);
        }
        let mapped_at = self.clock.capture_time(system_time)?;
        // The frame already existed when FrameArrived put it in the mailbox.
        // Bound the QPC estimate by that observation without moving older samples forward.
        let captured_at = mapped_at.min(acquired_at);
        if fresh_after.is_some_and(|start| captured_at < start) || !is_current() {
            return Ok(None);
        }
        if mapped_at > acquired_at {
            timing.timestamp_clamps += 1;
            timing.max_timestamp_clamp = timing.max_timestamp_clamp.max(mapped_at - acquired_at);
        }
        let readback_at = Instant::now();
        timing
            .first_frame_wait
            .get_or_insert_with(|| acquired_at.saturating_duration_since(self.started_at));
        timing.max_pool_wait = timing
            .max_pool_wait
            .max(acquired_at.saturating_duration_since(captured_at));
        timing.max_worker_wait = timing
            .max_worker_wait
            .max(readback_at.saturating_duration_since(acquired_at));
        *stage = "readback";
        let target = self.capture.target;
        let device = &self.capture.device;
        device.copy_pixels(&frame.0, target, self.region, &self.staging)?;
        device.flush();
        let bytes = device.read_staging(
            &self.staging,
            self.region,
            target.color,
            readback_at + REGION_READBACK_TIMEOUT,
            &is_current,
        );
        drop(frame);
        let Some(bytes) = bytes? else {
            return Ok(None);
        };
        if !is_current() {
            return Ok(None);
        }
        let conversion_at = Instant::now();
        timing.max_readback = timing
            .max_readback
            .max(conversion_at.duration_since(readback_at));
        *stage = "conversion";
        let rgba = target.color.convert(bytes, self.region)?;
        let frame = CapturedRegionFrame::new(self.region, rgba)?.with_capture_time(captured_at);
        timing.max_conversion = timing.max_conversion.max(conversion_at.elapsed());
        self.last_system_time = Some(system_time);
        Ok(Some(frame))
    }
}

fn contains_point(region: ScreenRect, point: ScreenPoint) -> bool {
    let x = i64::from(point.x) - i64::from(region.x);
    let y = i64::from(point.y) - i64::from(region.y);
    (0..i64::from(region.width)).contains(&x) && (0..i64::from(region.height)).contains(&y)
}

fn hit_window(point: ScreenPoint) -> HWND {
    // SAFETY: WindowFromPoint takes a physical point under the thread DPI context.
    unsafe {
        WindowFromPoint(POINT {
            x: point.x,
            y: point.y,
        })
    }
}

fn window_root(hwnd: HWND) -> HWND {
    // SAFETY: The query tolerates a missing or stale HWND.
    unsafe { GetAncestor(hwnd, GA_ROOT) }
}

fn post_wheel(hwnd: HWND, point: ScreenPoint, wheel_delta: i32) -> Result<()> {
    let (Ok(x), Ok(y), Ok(delta)) = (
        i16::try_from(point.x),
        i16::try_from(point.y),
        i16::try_from(wheel_delta),
    ) else {
        return Err(NianovaError::InvalidInput(
            "滚轮位置或步长超出 Win32 消息范围".into(),
        ));
    };
    let coordinates = u32::from(x as u16) | (u32::from(y as u16) << 16);
    // SAFETY: WM_MOUSEWHEEL carries packed integers and is posted only to this HWND.
    unsafe {
        PostMessageW(
            Some(hwnd),
            WM_MOUSEWHEEL,
            WPARAM((u32::from(delta as u16) << 16) as usize),
            LPARAM(coordinates as isize),
        )
    }
    .map_err(|err| win_error("未能向目标窗格发送滚轮事件", err))
}

pub(crate) fn scroll_wheel_at(point: ScreenPoint, wheel_delta: i32) -> Result<()> {
    let _dpi = ThreadDpi::enter()?;
    let hwnd = hit_window(point);
    // SAFETY: The foreground query does not require a caller-owned handle.
    if hwnd.is_invalid()
        || pointer_position()? != point
        || window_root(hwnd) != unsafe { GetForegroundWindow() }
    {
        return Err(NianovaError::Platform("光标不在目标窗口".into()));
    }
    post_wheel(hwnd, point, wheel_delta)
}

#[derive(Clone, Copy)]
struct ScrollTarget {
    root: u64,
    root_identity: (u32, u32),
    child: usize,
    thread: u32,
    pid: u32,
    region: ScreenRect,
    center: ScreenPoint,
}

fn window_identity(hwnd: HWND) -> (u32, u32) {
    let mut pid = 0;
    // SAFETY: The query tolerates a stale handle and pid is writable.
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (thread, pid)
}

impl ScrollTarget {
    fn capture_foreground(self, own_pid: u32) -> Option<u64> {
        // SAFETY: The foreground query requires no handle, and affinity is writable.
        let foreground = unsafe { GetForegroundWindow() };
        let mut affinity = 0;
        let tool_window = WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0;
        let is_capture_surface = window_identity(foreground).1 == own_pid
            && (unsafe { GetWindowLongW(foreground, GWL_EXSTYLE) } as u32 & tool_window)
                == tool_window
            && unsafe { GetWindowDisplayAffinity(foreground, &mut affinity) }.is_ok()
            && affinity == WDA_EXCLUDEFROMCAPTURE.0;
        (window_root(foreground).0 as usize as u64 == self.root || is_capture_surface)
            .then_some(foreground.0 as usize as u64)
    }

    fn cursor(self, is_current: &dyn Fn() -> bool) -> Option<ScreenPoint> {
        let point = pointer_position().ok()?;
        let root = HWND(self.root as usize as *mut _);
        let child = HWND(self.child as *mut _);
        // A directed operation need not own foreground focus. Both hit tests must
        // still reach the selected window, even after a control-panel click.
        (contains_point(self.region, point)
            && window_root(hit_window(point)) == root
            && window_identity(root) == self.root_identity
            && hit_window(self.center) == child
            && window_root(child) == root
            && window_identity(child) == (self.thread, self.pid)
            && is_current())
        .then_some(point)
    }

    fn is_uncovered(self) -> bool {
        struct Visibility {
            root: HWND,
            region: RECT,
            visible: bool,
        }

        unsafe extern "system" fn check(hwnd: HWND, param: LPARAM) -> BOOL {
            // SAFETY: EnumWindows invokes this synchronously with the exclusive state pointer.
            let state = unsafe { &mut *(param.0 as *mut Visibility) };
            let rect = visible_window_rect(hwnd, false);
            let region = state.region;
            if hwnd == state.root {
                state.visible = rect.is_some_and(|rect| {
                    rect.left <= region.left
                        && rect.top <= region.top
                        && rect.right >= region.right
                        && rect.bottom >= region.bottom
                });
                return false.into();
            }
            // The callback walks Z order. Any visible overlap before the target
            // can obscure the sampled region.
            (!rect.is_some_and(|rect| {
                rect.left < region.right
                    && region.left < rect.right
                    && rect.top < region.bottom
                    && region.top < rect.bottom
            }))
            .into()
        }

        let mut state = Visibility {
            root: HWND(self.root as usize as *mut _),
            region: RECT {
                left: self.region.x,
                top: self.region.y,
                right: self.region.x.saturating_add(self.region.width as i32),
                bottom: self.region.y.saturating_add(self.region.height as i32),
            },
            visible: false,
        };
        // SAFETY: State is local and the callback never escapes this enumeration.
        let _ = unsafe { EnumWindows(Some(check), LPARAM((&raw mut state) as isize)) };
        state.visible
    }
}

const UIA_SCROLL_IDLE: u8 = 0;
const UIA_SCROLL_READ_ONLY: u8 = 1;
const UIA_SCROLL_ACTION: u8 = 2;
static UIA_SCROLL_BUSY: AtomicU8 = AtomicU8::new(UIA_SCROLL_IDLE);

#[derive(Clone, Copy, PartialEq, Eq)]
enum UiaScrollState {
    Searching,
    Validated,
    Cancelled,
    FinishedWithoutAction,
}

struct UiaScrollSlot;

impl Drop for UiaScrollSlot {
    fn drop(&mut self) {
        UIA_SCROLL_BUSY.store(UIA_SCROLL_IDLE, Ordering::Release);
    }
}

struct UiaScrollWorker {
    slot: Option<UiaScrollSlot>,
    state: Arc<Mutex<UiaScrollState>>,
}

impl Drop for UiaScrollWorker {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        if *state == UiaScrollState::Searching {
            *state = UiaScrollState::FinishedWithoutAction;
        }
        // Keep the per-call lock through slot release. A late timeout must
        // never downgrade a slot already acquired by the next worker.
        drop(self.slot.take());
    }
}

fn cancel_uia_search(action: &Mutex<UiaScrollState>) -> bool {
    let mut state = action.lock().unwrap_or_else(|err| err.into_inner());
    match *state {
        UiaScrollState::Searching => {
            *state = UiaScrollState::Cancelled;
            UIA_SCROLL_BUSY.store(UIA_SCROLL_READ_ONLY, Ordering::Release);
            true
        }
        UiaScrollState::Cancelled | UiaScrollState::FinishedWithoutAction => true,
        UiaScrollState::Validated => false,
    }
}

fn scroll_via_uia(
    target: ScrollTarget,
    down: bool,
    allow_step: bool,
    is_current: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Option<RegionScroll> {
    let kind = if allow_step {
        UIA_SCROLL_ACTION
    } else {
        UIA_SCROLL_READ_ONLY
    };
    if let Err(active) =
        UIA_SCROLL_BUSY.compare_exchange(UIA_SCROLL_IDLE, kind, Ordering::AcqRel, Ordering::Acquire)
    {
        // A slow status query can never inject. A prior action may still be in flight.
        tracing::trace!(
            action_pending = active == UIA_SCROLL_ACTION,
            "target UIA worker busy"
        );
        return (active == UIA_SCROLL_ACTION).then_some(RegionScroll::Unavailable);
    }
    let slot = UiaScrollSlot;
    let (sender, receiver) = sync_channel(1);
    let deadline = Instant::now() + Duration::from_millis(if allow_step { 180 } else { 24 });
    let current = Arc::clone(&is_current);
    let action = Arc::new(Mutex::new(UiaScrollState::Searching));
    let provider_action = Arc::clone(&action);
    let worker = UiaScrollWorker {
        slot: Some(slot),
        state: Arc::clone(&action),
    };
    let spawned = std::thread::Builder::new()
        .name("nianova-uia-scroll".into())
        .spawn(move || {
            let still_current = || {
                Instant::now() < deadline
                    && current()
                    && *provider_action
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        != UiaScrollState::Cancelled
            };
            let result = ThreadDpi::enter().ok().and_then(|_dpi| {
                super::window_regions::try_scroll_uia(
                    target.center,
                    target.pid,
                    down,
                    allow_step,
                    || still_current() && target.cursor(&still_current).is_some(),
                    |rect| {
                        let cursor_in_pane = || {
                            target.cursor(&still_current).is_some_and(|point| {
                                rect.left <= point.x
                                    && point.x < rect.right
                                    && rect.top <= point.y
                                    && point.y < rect.bottom
                            })
                        };
                        cursor_in_pane() && target.is_uncovered() && cursor_in_pane()
                    },
                    || {
                        let mut action = provider_action
                            .lock()
                            .unwrap_or_else(|err| err.into_inner());
                        if *action != UiaScrollState::Searching
                            || !current()
                            || Instant::now() >= deadline
                        {
                            return false;
                        }
                        *action = UiaScrollState::Validated;
                        true
                    },
                )
            });
            // Make the slot available before waking the next caller.
            drop(worker);
            let _ = sender.send(result);
        });
    if spawned.is_err() {
        return None;
    }
    while is_current() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // Once a provider passes pane validation, it may already have received
            // the scroll. A wheel fallback is safe only while it is still searching.
            let cancelled = cancel_uia_search(&action);
            if !allow_step || cancelled {
                tracing::trace!(allow_step, "target UIA deadline permits wheel fallback");
                return None;
            }
            tracing::debug!("target UIA action may still be in flight");
            return Some(RegionScroll::Unavailable);
        }
        match receiver.recv_timeout(remaining.min(Duration::from_millis(12))) {
            Ok(Some(RegionScroll::OutsideTarget))
                if Instant::now() >= deadline && (!allow_step || cancel_uia_search(&action)) =>
            {
                // A provider that stopped at its deadline may report OutsideTarget.
                // The wheel path still revalidates the actual pointer and target.
                return None;
            }
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return (allow_step && !cancel_uia_search(&action))
                    .then_some(RegionScroll::Unavailable);
            }
        }
    }
    cancel_uia_search(&action);
    if let Ok(Some(RegionScroll::Sent(sent_at))) = receiver.try_recv() {
        // The caller left the target after the provider completed an action.
        // Report the known dispatch without waiting for an unresolved provider.
        return Some(RegionScroll::Sent(sent_at));
    }
    Some(RegionScroll::OutsideTarget)
}

fn resolve_scroll_target(
    window_id: u64,
    region: ScreenRect,
    is_current: &dyn Fn() -> bool,
) -> std::result::Result<ScrollTarget, ScrollTargetStatus> {
    let root = HWND(window_id as usize as *mut _);
    let root_identity = window_identity(root);
    // SAFETY: GetCurrentProcessId has no inputs.
    let own_pid = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() };
    if root_identity.0 == 0
        || root_identity.1 == own_pid
        || window_root(root) != root
        || !visible_window_rect(root, false).is_some_and(|rect| {
            rect.left <= region.x
                && rect.top <= region.y
                && i64::from(rect.right) >= i64::from(region.x) + i64::from(region.width)
                && i64::from(rect.bottom) >= i64::from(region.y) + i64::from(region.height)
        })
    {
        return Err(ScrollTargetStatus::Unavailable);
    }
    let center = ScreenPoint {
        x: region.x.saturating_add((region.width / 2) as i32),
        y: region.y.saturating_add((region.height / 2) as i32),
    };
    let child = hit_window(center);
    let (thread, pid) = window_identity(child);
    if thread == 0 || pid == own_pid || window_root(child) != root {
        return Err(ScrollTargetStatus::Outside);
    }
    let target = ScrollTarget {
        root: window_id,
        root_identity,
        child: child.0 as usize,
        thread,
        pid,
        region,
        center,
    };
    if let Ok(point) = pointer_position()
        && !contains_point(region, point)
    {
        if let Some(foreground) = target.capture_foreground(own_pid)
            && target.is_uncovered()
            && window_identity(root) == root_identity
            && hit_window(center) == child
            && window_identity(child) == (thread, pid)
            && target.capture_foreground(own_pid) == Some(foreground)
            && pointer_position().is_ok_and(|point| !contains_point(region, point))
            && is_current()
        {
            return Err(ScrollTargetStatus::Uncovered {
                pointer_inside: false,
                foreground,
            });
        }
        return Err(ScrollTargetStatus::Outside);
    }
    if target.cursor(is_current).is_none() || !target.is_uncovered() {
        return Err(ScrollTargetStatus::Outside);
    }
    Ok(target)
}

pub(crate) fn scroll_target_status(
    window_id: u64,
    region: ScreenRect,
) -> Result<ScrollTargetStatus> {
    region.checked_capture_pixels()?;
    let _dpi = ThreadDpi::enter()?;
    Ok(match resolve_scroll_target(window_id, region, &|| true) {
        Ok(target) => {
            // SAFETY: GetCurrentProcessId has no inputs.
            let own_pid = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() };
            target
                .capture_foreground(own_pid)
                .map_or(ScrollTargetStatus::Ready, |foreground| {
                    ScrollTargetStatus::Uncovered {
                        pointer_inside: true,
                        foreground,
                    }
                })
        }
        Err(status) => status,
    })
}

pub(crate) fn scroll_region(
    window_id: u64,
    region: ScreenRect,
    wheel_delta: i32,
    is_current: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<RegionScroll> {
    region.checked_capture_pixels()?;
    if !(1..=120).contains(&wheel_delta.unsigned_abs()) || window_id == 0 {
        return Ok(RegionScroll::Unavailable);
    }
    let _dpi = ThreadDpi::enter()?;
    let target = match resolve_scroll_target(window_id, region, &*is_current) {
        Ok(target) => target,
        Err(
            ScrollTargetStatus::Outside
            | ScrollTargetStatus::Uncovered {
                pointer_inside: false,
                ..
            },
        ) => {
            return Ok(RegionScroll::OutsideTarget);
        }
        Err(_) => return Ok(RegionScroll::Unavailable),
    };
    let child = HWND(target.child as *mut _);
    let root = HWND(target.root as usize as *mut _);
    let class_is = |hwnd, name: &str| {
        let mut buffer = [0; 64];
        // SAFETY: The supplied buffer is writable and the query tolerates a stale HWND.
        let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
        len > 0
            && buffer[..len as usize]
                .iter()
                .copied()
                .eq(name.encode_utf16())
    };
    // Chromium and Electron render windows consume fractional wheel deltas.
    // Unknown or traditional targets keep the full detent/UIA compatibility path.
    let fractional =
        class_is(root, "Chrome_WidgetWin_1") || class_is(child, "Chrome_RenderWidgetHostHWND");
    let wheel_delta = if fractional {
        wheel_delta
    } else {
        120 * wheel_delta.signum()
    };
    // UIA's SmallIncrement has no fractional magnitude. For a partial detent,
    // query the end position only and leave the actual step to the wheel path.
    let allow_step = wheel_delta.unsigned_abs() == 120;
    if let Some(outcome) =
        scroll_via_uia(target, wheel_delta < 0, allow_step, Arc::clone(&is_current))
    {
        tracing::trace!(path = "uia", ?outcome, "target scroll returned");
        return Ok(outcome);
    }
    let cursor_in_child = || {
        target
            .cursor(&*is_current)
            .filter(|&point| hit_window(point) == child)
    };
    if cursor_in_child().is_none() || !target.is_uncovered() {
        return Ok(RegionScroll::OutsideTarget);
    }
    let Some(point) = cursor_in_child() else {
        return Ok(RegionScroll::OutsideTarget);
    };
    if !is_current() {
        return Ok(RegionScroll::OutsideTarget);
    }
    let sent_at = Instant::now();
    let result = post_wheel(child, point, wheel_delta);
    tracing::trace!(
        path = "wheel",
        delta = wheel_delta,
        fractional,
        ?sent_at,
        posted = result.is_ok(),
        post_elapsed_us = sent_at.elapsed().as_micros() as u64,
        "target wheel post returned"
    );
    result?;
    Ok(RegionScroll::Sent(sent_at))
}

pub(crate) fn capture_desktop() -> Result<ScreenSnapshot> {
    // Run on a dedicated short-lived OS thread so RoInitialize(RO_INIT_MULTITHREADED)
    // and SetThreadDpiAwarenessContext never collide with STA pool threads (RPC_E_CHANGED_MODE).
    let handle = std::thread::Builder::new()
        .name("nianova-wgc-capture".into())
        .spawn(capture_desktop_on_mta_thread)
        .map_err(|err| NianovaError::Platform(format!("无法启动截图采集线程：{err}")))?;
    handle
        .join()
        .map_err(|_| NianovaError::Platform("截图采集线程异常中止，请重试".into()))?
}

fn capture_desktop_on_mta_thread() -> Result<ScreenSnapshot> {
    let started = Instant::now();
    let mut stage = "initialization";
    let result = (|| {
        let _dpi = ThreadDpi::enter()?;
        let _apartment = WinRtApartment::enter()?;
        let runtime_ms = elapsed_ms(started.elapsed());
        std::thread::scope(|scope| {
            // The caller already hid its windows. Wait for those compositor updates
            // while building capture resources, and require completion before starting WGC.
            let compositor = std::thread::Builder::new()
                .name("nianova-wgc-compositor".into())
                .spawn_scoped(scope, || {
                    let began = Instant::now();
                    flush_compositor()?;
                    Ok::<_, NianovaError>(began.elapsed())
                })
                .map_err(|err| {
                    NianovaError::Platform(format!("无法启动桌面重绘等待线程：{err}"))
                })?;
            if !GraphicsCaptureSession::IsSupported()
                .map_err(|err| win_error("无法检测 Windows 截图功能", err))?
            {
                return Err(NianovaError::Platform(
                    "当前 Windows 设备不支持 Windows Graphics Capture".into(),
                ));
            }
            let deadline = started + CAPTURE_TIMEOUT;
            stage = "display_enumeration";
            let enumeration = Instant::now();
            let monitors = monitor_layout()?;
            let targets = capture_targets(&monitors)?;
            let enumeration_ms = elapsed_ms(enumeration.elapsed());
            stage = "device";
            let device_start = Instant::now();
            let mut devices = BTreeMap::new();
            let mut outputs = Vec::with_capacity(targets.len());
            for (target, adapter) in &targets {
                if Instant::now() >= deadline {
                    return Err(timed_out());
                }
                // capture_targets clones the same DXGI interface for every output of an adapter.
                let key = adapter.as_raw() as usize;
                let device = match devices.entry(key) {
                    std::collections::btree_map::Entry::Occupied(entry) => Arc::clone(entry.get()),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        Arc::clone(entry.insert(Arc::new(CaptureDevice::new(adapter)?)))
                    }
                };
                outputs.push((*target, device));
            }
            let device_ms = elapsed_ms(device_start.elapsed());
            stage = "pool_prepare";
            let preparation = Instant::now();
            // The D3D11 device supports concurrent resource creation. The immediate
            // context stays on this worker and each output owns its capture pool.
            let parallel_count = outputs.len().saturating_sub(1).min(3);
            let mut workers = Vec::with_capacity(parallel_count);
            for (target, device) in outputs.drain(..parallel_count) {
                workers.push(
                    std::thread::Builder::new()
                        .name("nianova-wgc-prepare".into())
                        .spawn_scoped(scope, move || {
                            let _dpi = ThreadDpi::enter()?;
                            let _apartment = WinRtApartment::enter()?;
                            DesktopOutput::prepare(target, device, deadline)
                        })
                        .map_err(|err| {
                            NianovaError::Platform(format!("无法启动显示器截图准备线程：{err}"))
                        })?,
                );
            }
            let local = outputs
                .into_iter()
                .map(|(target, device)| DesktopOutput::prepare(target, device, deadline))
                .collect::<Result<Vec<_>>>();
            let mut pending = Vec::with_capacity(targets.len());
            // Join all workers, including on errors, before using the prepared pools.
            for worker in workers {
                pending.push(worker.join().map_err(|_| {
                    NianovaError::Platform("显示器截图准备线程异常中止，请重试".into())
                })?);
            }
            let mut pending = pending.into_iter().collect::<Result<Vec<_>>>()?;
            pending.extend(local?);
            let preparation_ms = elapsed_ms(preparation.elapsed());
            let staging_max_ms = pending
                .iter()
                .map(|output| output.staging_ms)
                .max()
                .unwrap_or(0);
            let pool_session_max_ms = pending
                .iter()
                .map(|output| output.pool_session_ms)
                .max()
                .unwrap_or(0);
            stage = "compositor";
            let compositor_wait = Instant::now();
            let flush_ms = elapsed_ms(compositor.join().map_err(|_| {
                NianovaError::Platform("桌面重绘等待线程异常中止，请重试".into())
            })??);
            let flush_wait_ms = elapsed_ms(compositor_wait.elapsed());
            stage = "window_enumeration";
            let window_enumeration = Instant::now();
            let windows = detected_windows(&monitors);
            let cursor = pointer_position()?;
            let initialized = Instant::now();
            let window_enumeration_ms = elapsed_ms(initialized.duration_since(window_enumeration));
            stage = "first_frame";
            for output in &pending {
                if Instant::now() >= deadline {
                    return Err(timed_out());
                }
                output.capture.start()?;
            }
            let session_start_ms = elapsed_ms(initialized.elapsed());
            let frozen = pending
                .iter()
                .map(|output| output.capture.wait_first(deadline))
                .collect::<Result<Vec<_>>>()?;
            let first_frame_ms = frozen
                .iter()
                .map(|(_, arrived)| elapsed_ms(arrived.saturating_duration_since(initialized)))
                .max()
                .unwrap_or(0);
            let readback = Instant::now();
            stage = "readback";
            for (output, (frame, _)) in pending.iter().zip(&frozen) {
                let capture = &output.capture;
                capture.device.copy_pixels(
                    &frame.0,
                    capture.target,
                    capture.target.monitor.bounds,
                    &output.staging,
                )?;
            }
            let adapter_count = devices.len();
            for device in devices.values() {
                device.flush();
            }
            let deadline = readback + READBACK_TIMEOUT;
            let raw = pending
                .iter()
                .zip(frozen)
                .map(|(output, (frame, _))| {
                    let capture = &output.capture;
                    let target = capture.target;
                    let bytes = capture.device.read_staging(
                        &output.staging,
                        target.monitor.bounds,
                        target.color,
                        deadline,
                        || true,
                    );
                    drop(frame);
                    Ok((target, bytes?.ok_or_else(timed_out)?))
                })
                .collect::<Result<Vec<_>>>()?;
            let unload = Instant::now();
            drop(pending);
            drop(devices);
            let conversion = Instant::now();
            stage = "conversion";
            let frames = raw
                .into_par_iter()
                .map(|(target, bytes)| {
                    let rgba = target.color.convert(bytes, target.monitor.bounds)?;
                    ScreenFrame::new(target.monitor, rgba)
                })
                .collect::<Result<Vec<_>>>()?;
            let conversion_ms = elapsed_ms(conversion.elapsed());
            let layout_validation = Instant::now();
            stage = "layout_validation";
            let before = targets
                .into_iter()
                .map(|(target, _)| target)
                .collect::<Vec<_>>();
            let after = capture_targets(&monitor_layout()?)?
                .into_iter()
                .map(|(target, _)| target)
                .collect::<Vec<_>>();
            validate_unchanged_targets(&before, &after)?;
            let snapshot = finish_capture(&monitors, frames, cursor, windows)?;
            let fp16_monitors = before
                .iter()
                .filter(|target| target.color != CaptureColor::Sdr)
                .count();
            tracing::info!(
                mode = "desktop",
                monitors = monitors.len(),
                adapters = adapter_count,
                fp16_monitors,
                initialization_ms = elapsed_ms(initialized.duration_since(started)),
                runtime_ms,
                enumeration_ms,
                device_ms,
                preparation_ms,
                staging_max_ms,
                pool_session_max_ms,
                flush_ms,
                flush_wait_ms,
                window_enumeration_ms,
                session_start_ms,
                first_frame_ms,
                readback_ms = elapsed_ms(unload.duration_since(readback)),
                unload_ms = elapsed_ms(conversion.duration_since(unload)),
                conversion_ms,
                layout_validation_ms = elapsed_ms(layout_validation.elapsed()),
                total_ms = elapsed_ms(started.elapsed()),
                "Windows capture completed"
            );
            Ok(snapshot)
        })
    })();
    if result.is_err() {
        tracing::warn!(
            mode = "desktop",
            stage,
            elapsed_ms = elapsed_ms(started.elapsed()),
            "Windows capture failed"
        );
    }
    result
}

struct DesktopOutput {
    staging: ID3D11Texture2D,
    capture: PendingCapture,
    staging_ms: u64,
    pool_session_ms: u64,
}

impl DesktopOutput {
    fn prepare(
        target: CaptureTarget,
        device: Arc<CaptureDevice>,
        deadline: Instant,
    ) -> Result<Self> {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        let staging_start = Instant::now();
        let staging = device.create_staging(target.monitor.bounds, target.color)?;
        let pool_start = Instant::now();
        let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()
            .map_err(|err| win_error("无法初始化 Windows 显示器截图接口", err))?;
        let capture = PendingCapture::prepare(target, device, &interop, FrameDelivery::First)?;
        Ok(Self {
            capture,
            staging,
            staging_ms: elapsed_ms(pool_start.duration_since(staging_start)),
            pool_session_ms: elapsed_ms(pool_start.elapsed()),
        })
    }
}

fn flush_compositor() -> Result<()> {
    // SAFETY: DwmFlush takes no pointers. Wait for composition after the caller hides its windows.
    unsafe { DwmFlush() }.map_err(|err| win_error("等待桌面完成重绘失败", err))?;
    let _ = unsafe { DwmFlush() };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::process::CommandExt;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    struct ProcessGpuSampler {
        child: Child,
        requests: Option<ChildStdin>,
        responses: BufReader<ChildStdout>,
    }

    impl ProcessGpuSampler {
        fn start() -> std::io::Result<Self> {
            // Keep the same sampler alive across rounds so launching a shell does not change
            // each round's cadence. Only this test process's counters are returned.
            let script = r#"
                $ErrorActionPreference = 'Stop'
                while ($line = [Console]::ReadLine()) {
                    try {
                        $prefix = "pid_" + [uint32]$line + "_"
                        $rows = @(Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUProcessMemory -Filter "Name LIKE '$prefix%'" |
                            Where-Object { $_.Name.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) })
                        [uint64]$dedicated = 0
                        [uint64]$shared = 0
                        foreach ($row in $rows) {
                            $dedicated += [uint64]$row.DedicatedUsage
                            $shared += [uint64]$row.SharedUsage
                        }
                        [Console]::WriteLine("$($rows.Count) $dedicated $shared")
                    } catch {
                        [Console]::WriteLine("error: $($_.Exception.Message)")
                    }
                }
            "#;
            let powershell = std::path::PathBuf::from(
                std::env::var_os("SystemRoot").expect("Windows system root"),
            )
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
            let mut child = Command::new(powershell)
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let requests = child.stdin.take().expect("piped sampler input");
            let responses = BufReader::new(child.stdout.take().expect("piped sampler output"));
            Ok(Self {
                child,
                requests: Some(requests),
                responses,
            })
        }

        fn sample(&mut self) -> std::io::Result<[u64; 3]> {
            let input = self.requests.as_mut().expect("sampler is open");
            writeln!(input, "{}", std::process::id())?;
            input.flush()?;
            let mut response = String::new();
            self.responses.read_line(&mut response)?;
            let samples = response
                .split_whitespace()
                .map(str::parse::<u64>)
                .collect::<std::result::Result<Vec<_>, _>>();
            samples
                .ok()
                .and_then(|values| values.try_into().ok())
                .ok_or_else(|| std::io::Error::other(format!("GPU sampler output: {response:?}")))
        }
    }

    impl Drop for ProcessGpuSampler {
        fn drop(&mut self) {
            drop(self.requests.take());
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "queries only this process's Windows GPU counters without capture or windows"]
    fn native_process_gpu_sampler_queries_own_pid() {
        let mut sampler = ProcessGpuSampler::start().unwrap();
        let sample = sampler.sample().unwrap();
        eprintln!("GPU sampler PID {}: {sample:?}", std::process::id());
    }

    #[test]
    fn busy_read_only_uia_allows_fallback_but_a_pending_action_blocks_it() {
        let target = ScrollTarget {
            root: 0,
            root_identity: (0, 0),
            child: 0,
            thread: 0,
            pid: 0,
            region: ScreenRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            center: ScreenPoint { x: 0, y: 0 },
        };
        let current: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(|| panic!("the busy branch must not inspect the target or dispatch anything"));
        assert_eq!(
            UIA_SCROLL_BUSY.compare_exchange(
                UIA_SCROLL_IDLE,
                UIA_SCROLL_READ_ONLY,
                Ordering::AcqRel,
                Ordering::Acquire
            ),
            Ok(UIA_SCROLL_IDLE)
        );
        let slot = UiaScrollSlot;
        assert!(scroll_via_uia(target, true, false, Arc::clone(&current)).is_none());
        assert!(scroll_via_uia(target, true, true, Arc::clone(&current)).is_none());
        assert_eq!(
            UIA_SCROLL_BUSY.load(Ordering::Acquire),
            UIA_SCROLL_READ_ONLY
        );
        UIA_SCROLL_BUSY.store(UIA_SCROLL_ACTION, Ordering::Release);
        for allow_step in [false, true] {
            assert!(matches!(
                scroll_via_uia(target, true, allow_step, Arc::clone(&current)),
                Some(RegionScroll::Unavailable)
            ));
        }
        drop(slot);
        assert_eq!(UIA_SCROLL_BUSY.load(Ordering::Acquire), UIA_SCROLL_IDLE);

        // Keep this in the same test so no other test can own the global slot.
        for (initial, may_fallback) in [
            (UiaScrollState::Searching, true),
            (UiaScrollState::Validated, false),
        ] {
            let state = Arc::new(Mutex::new(initial));
            assert_eq!(
                UIA_SCROLL_BUSY.compare_exchange(
                    UIA_SCROLL_IDLE,
                    UIA_SCROLL_ACTION,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ),
                Ok(UIA_SCROLL_IDLE)
            );
            let worker = UiaScrollWorker {
                slot: Some(UiaScrollSlot),
                state: Arc::clone(&state),
            };
            assert_eq!(cancel_uia_search(&state), may_fallback);
            assert_eq!(
                matches!(*state.lock().unwrap(), UiaScrollState::Cancelled),
                may_fallback
            );
            assert_eq!(
                UIA_SCROLL_BUSY.load(Ordering::Acquire),
                if may_fallback {
                    UIA_SCROLL_READ_ONLY
                } else {
                    UIA_SCROLL_ACTION
                }
            );
            let concurrent = scroll_via_uia(target, true, true, Arc::clone(&current));
            if may_fallback {
                assert!(
                    concurrent.is_none(),
                    "cancelled search permits a revalidated wheel"
                );
            } else {
                assert!(
                    matches!(concurrent, Some(RegionScroll::Unavailable)),
                    "claimed action prohibits another injection"
                );
            }
            drop(worker);
            assert_eq!(UIA_SCROLL_BUSY.load(Ordering::Acquire), UIA_SCROLL_IDLE);
            UIA_SCROLL_BUSY.store(UIA_SCROLL_ACTION, Ordering::Release);
            let replacement = UiaScrollSlot;
            assert_eq!(cancel_uia_search(&state), may_fallback);
            assert_eq!(UIA_SCROLL_BUSY.load(Ordering::Acquire), UIA_SCROLL_ACTION);
            drop(replacement);
        }

        // The old worker can finish searching before its caller observes a timeout.
        let finished = Arc::new(Mutex::new(UiaScrollState::Searching));
        UIA_SCROLL_BUSY.store(UIA_SCROLL_ACTION, Ordering::Release);
        drop(UiaScrollWorker {
            slot: Some(UiaScrollSlot),
            state: Arc::clone(&finished),
        });
        assert!(matches!(
            *finished.lock().unwrap(),
            UiaScrollState::FinishedWithoutAction
        ));
        assert_eq!(
            UIA_SCROLL_BUSY.compare_exchange(
                UIA_SCROLL_IDLE,
                UIA_SCROLL_ACTION,
                Ordering::AcqRel,
                Ordering::Acquire,
            ),
            Ok(UIA_SCROLL_IDLE)
        );
        let replacement = UiaScrollSlot;
        assert!(cancel_uia_search(&finished));
        assert!(cancel_uia_search(&finished));
        assert_eq!(UIA_SCROLL_BUSY.load(Ordering::Acquire), UIA_SCROLL_ACTION);
        assert!(matches!(
            scroll_via_uia(target, true, true, current),
            Some(RegionScroll::Unavailable)
        ));
        drop(replacement);
        assert_eq!(UIA_SCROLL_BUSY.load(Ordering::Acquire), UIA_SCROLL_IDLE);
    }

    #[test]
    fn scroll_status_rejects_missing_target_and_invalid_region() {
        let bounds = ScreenRect {
            x: -1300,
            y: -140,
            width: 800,
            height: 640,
        };
        assert_eq!(
            scroll_target_status(0, bounds).unwrap(),
            ScrollTargetStatus::Unavailable
        );
        assert!(matches!(
            scroll_target_status(0, ScreenRect { width: 0, ..bounds }),
            Err(NianovaError::InvalidInput(_)),
        ));
    }

    #[test]
    fn region_stream_reset_discards_queued_samples_and_changes_generation() {
        let bounds = ScreenRect {
            x: -20,
            y: 8,
            width: 1,
            height: 1,
        };
        let sample = || CapturedRegionFrame::new(bounds, vec![7, 13, 19, 255]).unwrap();
        let frames = Arc::new((
            Mutex::new(RegionFrames {
                queue: VecDeque::from([sample(), sample()]),
                streaming: true,
                ..RegionFrames::default()
            }),
            Condvar::new(),
        ));
        let mut session = RegionSession {
            frames: Arc::clone(&frames),
            stop: None,
            worker: None,
        };
        session.reset_stream(false).unwrap();
        assert!(session.next_frame(Duration::ZERO).unwrap().is_none());
        {
            let state = frames.0.lock().unwrap();
            assert!(!state.streaming);
            assert_eq!(state.generation, 1);
        }
        session.reset_stream(true).unwrap();
        assert!(session.next_frame(Duration::ZERO).unwrap().is_none());
        {
            let mut state = frames.0.lock().unwrap();
            assert!(state.streaming);
            assert_eq!(state.generation, 2);
            state.queue.push_back(sample());
        }
        assert_eq!(
            session.next_frame(Duration::ZERO).unwrap().unwrap().rgba(),
            [7, 13, 19, 255]
        );
        assert!(session.next_frame(Duration::ZERO).unwrap().is_none());
    }

    #[test]
    fn region_clock_preserves_qpc_sample_time_across_queue_delay() {
        let clock = FrameClock::new().unwrap();
        let mut frequency = 0;
        let mut ticks = 0;
        let before = Instant::now();
        // SAFETY: Both pointers refer to writable i64 values.
        unsafe {
            assert!(QueryPerformanceFrequency(&mut frequency).as_bool());
            assert!(QueryPerformanceCounter(&mut ticks).as_bool());
        }
        let after = Instant::now();
        let stamp = (i128::from(ticks) * 10_000_000 / i128::from(frequency)) as i64;
        let previous = stamp - 500_000;
        let sampled = clock.capture_time(previous).unwrap();
        let fresh_after = before - Duration::from_millis(25);
        let tolerance = Duration::from_millis(3);
        assert!(
            (before - tolerance..=after + tolerance).contains(&clock.capture_time(stamp).unwrap())
        );
        assert!(sampled < fresh_after);
        assert_eq!(
            clock.capture_time(stamp).unwrap() - sampled,
            Duration::from_millis(50)
        );
        assert!(clock.capture_time(i64::MIN).is_err());
        assert!(clock.capture_time(i64::MAX).is_err());
    }

    #[test]
    fn region_clock_maps_qpc_ticks_on_both_sides_of_the_mailbox_boundary() {
        let observed_at = Instant::now();
        let qpc_at_observation = 100_000;
        let clock = FrameClock {
            system_time: i128::from(qpc_at_observation),
            anchor: observed_at,
        };
        let before = clock.capture_time(qpc_at_observation - 1).unwrap();
        let exact = clock.capture_time(qpc_at_observation).unwrap();
        let after = clock.capture_time(qpc_at_observation + 1).unwrap();
        assert_eq!(observed_at - before, Duration::from_nanos(100));
        assert_eq!(exact, observed_at);
        assert_eq!(after - observed_at, Duration::from_nanos(100));
        assert!(before < observed_at && after > observed_at);
    }

    #[test]
    fn region_session_drop_wakes_and_joins_its_worker() {
        let frames = Arc::new((Mutex::new(RegionFrames::default()), Condvar::new()));
        let worker_frames = Arc::clone(&frames);
        let (stop, wake) = sync_channel(1);
        let worker = std::thread::spawn(move || {
            wake.recv_timeout(Duration::from_secs(2))
                .expect("drop must wake the worker");
            let mut state = worker_frames.0.lock().unwrap();
            assert!(state.cancelled);
            state.stopped = true;
        });
        drop(RegionSession {
            frames: Arc::clone(&frames),
            stop: Some(stop),
            worker: Some(worker),
        });
        assert!(
            frames.0.lock().unwrap().stopped,
            "drop returned before worker cleanup"
        );
        assert_eq!(Arc::strong_count(&frames), 1);
    }

    #[test]
    #[ignore = "prepares two real monitor pools without starting capture or creating windows"]
    fn native_prepare_same_adapter_outputs_in_parallel_and_release_device() {
        let _dpi = ThreadDpi::enter().unwrap();
        let _apartment = WinRtApartment::enter().unwrap();
        let targets = capture_targets(&monitor_layout().unwrap()).unwrap();
        let ((left, adapter), (right, other_adapter)) = targets
            .iter()
            .enumerate()
            .find_map(|(index, left)| {
                targets[index + 1..]
                    .iter()
                    .find(|right| left.1.as_raw() == right.1.as_raw())
                    .map(|right| (left, right))
            })
            .expect("two active outputs on one adapter are required");
        assert_ne!(left.monitor.id, right.monitor.id);
        assert_eq!(adapter.as_raw(), other_adapter.as_raw());

        let device = Arc::new(CaptureDevice::new(adapter).unwrap());
        let weak = Arc::downgrade(&device);
        let wrapper = device.winrt.resolve().unwrap();
        let barrier = std::sync::Barrier::new(2);
        let prepare = |target| {
            let apartment = WinRtApartment::enter();
            barrier.wait();
            let _apartment = apartment.unwrap();
            DesktopOutput::prepare(
                target,
                Arc::clone(&device),
                Instant::now() + CAPTURE_TIMEOUT,
            )
            .unwrap()
        };
        let (left_output, right_output) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| prepare(*left));
            let right_output = prepare(*right);
            (worker.join().unwrap(), right_output)
        });
        assert!(Arc::ptr_eq(
            &left_output.capture.device,
            &right_output.capture.device
        ));
        assert_ne!(
            left_output.capture.pool.as_raw(),
            right_output.capture.pool.as_raw()
        );
        assert_ne!(left_output.staging.as_raw(), right_output.staging.as_raw());
        assert_eq!(left_output.capture.target, *left);
        assert_eq!(right_output.capture.target, *right);
        let left_callback = Arc::clone(&left_output.capture.callback);
        let right_callback = Arc::clone(&right_output.capture.callback);

        drop(device);
        drop(left_output);
        assert!(left_callback.lock().unwrap().closed);
        assert!(!right_callback.lock().unwrap().closed);
        assert!(
            weak.upgrade().is_some(),
            "the second output still owns the device"
        );
        wrapper.Trim().unwrap();
        drop(right_output);
        assert!(right_callback.lock().unwrap().closed);
        assert!(
            weak.upgrade().is_none(),
            "the capture device retained an owner"
        );
        assert!(
            wrapper.Trim().is_err(),
            "last device owner did not close the retained WinRT wrapper"
        );
        eprintln!("prepared and closed without starting capture: {left:?}, {right:?}");
    }

    #[test]
    #[ignore = "uses D3D11 with synthetic textures and does not capture the desktop"]
    fn native_staging_readback_packs_odd_rows_and_releases_mapping() {
        use windows::Win32::Graphics::Direct3D11::{D3D11_SUBRESOURCE_DATA, D3D11_USAGE_DEFAULT};

        let _apartment = WinRtApartment::enter().unwrap();
        // SAFETY: DXGI initializes the factory and validates the adapter index.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.unwrap();
        let adapter = unsafe { factory.EnumAdapters1(0) }.unwrap();
        let device = CaptureDevice::new(&adapter).unwrap();
        let region = ScreenRect {
            x: -9,
            y: 13,
            width: 1801,
            height: 1100,
        };
        for color in [
            CaptureColor::Sdr,
            CaptureColor::Hdr {
                sdr_white_level: 2000,
            },
        ] {
            let (_, format, pixel_bytes) = color.formats();
            let row_bytes = region.width as usize * pixel_bytes;
            let source_pitch = row_bytes + 64;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: region.width,
                Height: region.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                ..Default::default()
            };
            let staging = device.create_staging(region, color).unwrap();
            for phase in [0, 1] {
                let mut input = vec![0xd3; source_pitch * region.height as usize];
                let mut expected = Vec::with_capacity(row_bytes * region.height as usize);
                for (y, row) in input.chunks_exact_mut(source_pitch).enumerate() {
                    for (x, pixel) in row[..row_bytes].chunks_exact_mut(pixel_bytes).enumerate() {
                        let code = ((x * 17 + y * 31 + phase * 83) % 251) as u8;
                        if color == CaptureColor::Sdr {
                            pixel.copy_from_slice(&[code, code / 2, 250 - code, 0]);
                        } else {
                            for (dst, value) in pixel.as_chunks_mut::<2>().0.iter_mut().zip([
                                code as f32 / 32.0,
                                0.36,
                                0.0,
                                1.0,
                            ]) {
                                dst.copy_from_slice(&half::f16::from_f32(value).to_le_bytes());
                            }
                        }
                    }
                    expected.extend_from_slice(&row[..row_bytes]);
                }
                let initial = D3D11_SUBRESOURCE_DATA {
                    pSysMem: input.as_ptr().cast(),
                    SysMemPitch: source_pitch as u32,
                    SysMemSlicePitch: 0,
                };
                let mut texture = None;
                // SAFETY: The input covers all rows and the source and staging formats agree.
                unsafe {
                    device
                        .native
                        .CreateTexture2D(&desc, Some(&initial), Some(&mut texture))
                        .unwrap();
                    device
                        .context
                        .CopyResource(&staging, texture.as_ref().unwrap());
                }
                device.flush();
                let deadline = Instant::now() + READBACK_TIMEOUT;
                assert!(
                    device
                        .read_staging(&staging, region, color, deadline, || false)
                        .unwrap()
                        .is_none()
                );
                let mapped = device
                    .map_texture(&staging, deadline, || true)
                    .unwrap()
                    .unwrap();
                let pitch = mapped.data.RowPitch as usize;
                assert!(pitch >= row_bytes);
                drop(mapped);
                let actual = device
                    .read_staging(&staging, region, color, deadline, || true)
                    .unwrap()
                    .unwrap();
                assert_eq!(actual.len(), expected.len());
                assert!(
                    actual == expected,
                    "corrupted readback for {color:?}, phase {phase}"
                );
                eprintln!("{color:?} phase {phase}: row bytes {row_bytes}, mapped pitch {pitch}");
            }
        }
    }

    #[test]
    fn empty_frame_pool_distinguishes_null_frames_from_failures() {
        use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, S_OK};
        use windows::core::Error;

        let empty = Error::empty();
        assert_eq!(empty.code(), S_OK);
        assert!(is_empty_frame_pool_error(&empty));
        assert!(is_empty_frame_pool_error(&Error::from_hresult(E_POINTER)));
        for code in [E_FAIL, E_ACCESSDENIED] {
            assert!(
                !is_empty_frame_pool_error(&Error::from_hresult(code)),
                "{code:?}"
            );
        }
    }

    #[test]
    fn region_session_rejects_invalid_or_outside_monitor_bounds() {
        let _dpi = ThreadDpi::enter().expect("physical monitor coordinates required");
        let monitor = monitor_layout()
            .unwrap()
            .into_iter()
            .next()
            .expect("Windows monitor required");
        let bounds = monitor.bounds;
        for region in [
            ScreenRect { width: 0, ..bounds },
            ScreenRect {
                x: i32::MAX,
                width: 1,
                height: 1,
                ..bounds
            },
        ] {
            let result = start_region_session(monitor.id, region).map(|_| ());
            assert!(
                matches!(&result, Err(NianovaError::InvalidInput(message)) if message == "invalid capture rectangle"),
                "invalid region {region:?} for monitor bounds {bounds:?}: {result:?}"
            );
        }
        let right = bounds.x + i32::try_from(bounds.width).unwrap();
        let bottom = bounds.y + i32::try_from(bounds.height).unwrap();
        for (x, y) in [
            (bounds.x - 1, bounds.y),
            (bounds.x, bounds.y - 1),
            (right, bounds.y),
            (bounds.x, bottom),
        ] {
            let region = ScreenRect {
                x,
                y,
                width: 1,
                height: 1,
            };
            let result = start_region_session(monitor.id, region).map(|_| ());
            assert!(
                matches!(&result, Err(NianovaError::InvalidInput(message)) if message == "区域必须完全位于指定显示器内"),
                "out-of-monitor region {region:?} for monitor bounds {bounds:?}: {result:?}"
            );
        }
    }

    #[test]
    fn region_fits_monitor_uses_exclusive_edges_at_negative_coordinates() {
        let rect = |x, y, width, height| ScreenRect {
            x,
            y,
            width,
            height,
        };
        let bounds = rect(-120, -80, 100, 60);

        assert!(region_fits_monitor(bounds, bounds));
        assert!(region_fits_monitor(rect(-21, -21, 1, 1), bounds));
        for region in [
            rect(-20, -21, 1, 1),
            rect(-21, -20, 1, 1),
            rect(-21, -21, 2, 1),
            rect(-21, -21, 1, 2),
            rect(-121, -80, 2, 1),
            rect(-120, -81, 1, 2),
        ] {
            assert!(!region_fits_monitor(region, bounds), "{region:?}");
        }
    }

    fn test_monitor(id: u64, x: i32, width: u32, height: u32, dpi: u32) -> ScreenMonitor {
        ScreenMonitor {
            id,
            bounds: ScreenRect {
                x,
                y: 0,
                width,
                height,
            },
            dpi,
        }
    }

    #[test]
    fn clipping_maximized_border_stays_on_its_monitor() {
        let left = test_monitor(1, -3000, 3000, 1800, 144);
        let primary = test_monitor(2, 0, 1920, 1080, 96);
        let border = RECT {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 1088,
        };
        assert_eq!(clip_window_bounds(border, &[primary]), Some(primary.bounds));
        assert_eq!(
            clip_window_bounds(border, &[left, primary]),
            Some(ScreenRect {
                x: -8,
                y: 0,
                width: 1928,
                height: 1088
            })
        );
    }

    #[test]
    fn clipping_uses_physical_intersections_across_offset_mixed_dpi_monitors() {
        let mut left = test_monitor(1, -100, 100, 80, 144);
        left.bounds.y = -30;
        let right = test_monitor(2, 0, 100, 100, 96);
        let spanning = RECT {
            left: -130,
            top: -50,
            right: 40,
            bottom: 90,
        };
        let expected = Some(ScreenRect {
            x: -100,
            y: -30,
            width: 140,
            height: 120,
        });
        assert_eq!(clip_window_bounds(spanning, &[left, right]), expected);
        assert_eq!(clip_window_bounds(spanning, &[right, left]), expected);
        let gap = RECT {
            left: 0,
            top: -30,
            right: 20,
            bottom: -10,
        };
        assert_eq!(clip_window_bounds(gap, &[left, right]), None);
        assert_eq!(clip_window_bounds(spanning, &[]), None);
    }

    #[test]
    fn clipping_discards_tiny_windows_after_intersection() {
        let monitor = test_monitor(1, 0, 100, 100, 96);
        for (left, top, right, bottom, expected) in [
            (
                0,
                0,
                8,
                8,
                Some(ScreenRect {
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 8,
                }),
            ),
            (0, 0, 7, 8, None),
            (0, 0, 8, 7, None),
            (-100, 0, 7, 50, None),
            (0, -100, 50, 7, None),
            (100, 0, 125, 30, None),
            (40, 40, 20, 60, None),
        ] {
            assert_eq!(
                clip_window_bounds(
                    RECT {
                        left,
                        top,
                        right,
                        bottom
                    },
                    &[monitor]
                ),
                expected,
                "{left}, {top}, {right}, {bottom}"
            );
        }
    }

    #[test]
    fn native_window_enumeration_filters_and_deduplicates_in_z_order() {
        use windows::Win32::Foundation::{COLORREF, HINSTANCE, LRESULT, WPARAM};
        use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOP, RegisterClassW,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetLayeredWindowAttributes, SetWindowPos,
            WINDOW_EX_STYLE, WNDCLASSW, WS_EX_NOACTIVATE, WS_MINIMIZE, WS_POPUP, WS_VISIBLE,
        };
        use windows::core::{PCWSTR, w};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

        unsafe extern "system" fn window_proc(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            // SAFETY: The system supplies these parameters to the registered window procedure.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                // SAFETY: The fixture owns this window on this thread.
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }

        let _dpi = ThreadDpi::enter().unwrap();
        let monitors = monitor_layout().unwrap();
        let origin = monitors
            .iter()
            .find(|monitor| monitor.bounds.x == 0 && monitor.bounds.y == 0)
            .expect("expected a primary display")
            .bounds;
        // SAFETY: This obtains the handle of the current executable.
        let module = unsafe { GetModuleHandleW(std::ptr::null()) };
        assert!(!module.is_null());
        let instance = HINSTANCE(module);
        let shell_class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("WorkerW"),
            ..Default::default()
        };
        // SAFETY: The class is local to the test process and uses the default window procedure.
        assert_ne!(unsafe { RegisterClassW(&shell_class) }, 0);
        let create = |class: PCWSTR, offset, width, exstyle: WINDOW_EX_STYLE, style| {
            // SAFETY: The class names are static and the fixture owns the created window.
            TestWindow(
                unsafe {
                    CreateWindowExW(
                        exstyle | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                        class,
                        w!("Nianova enumeration test"),
                        WS_POPUP | style,
                        origin.x + offset,
                        origin.y + 24,
                        width,
                        48,
                        None,
                        None,
                        Some(instance),
                        None,
                    )
                }
                .unwrap(),
            )
        };
        let normal = WINDOW_EX_STYLE::default();
        let back = create(w!("STATIC"), 24, 65, normal, WS_VISIBLE);
        let front = create(w!("STATIC"), 40, 61, normal, WS_VISIBLE);
        let duplicate = create(w!("STATIC"), 24, 65, normal, WS_VISIBLE);
        // SAFETY: The owned window is raised without activating it or moving it.
        unsafe {
            SetWindowPos(
                front.0,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
        }
        .unwrap();
        let hidden = create(w!("STATIC"), 49, 42, normal, Default::default());
        let minimized = create(w!("STATIC"), 49, 42, normal, WS_VISIBLE | WS_MINIMIZE);
        let tiny = create(w!("STATIC"), 49, 7, normal, WS_VISIBLE);
        let shell = create(w!("WorkerW"), 49, 42, normal, WS_VISIBLE);
        let ghost = create(w!("STATIC"), 49, 42, WS_EX_TRANSPARENT, WS_VISIBLE);
        let layered = create(w!("STATIC"), 49, 42, WS_EX_LAYERED, WS_VISIBLE);
        let cloaked = create(w!("STATIC"), 49, 42, normal, WS_VISIBLE);
        // SAFETY: Both handles are owned by this test. DWM receives a live BOOL.
        unsafe {
            SetLayeredWindowAttributes(layered.0, COLORREF(0), 0, LWA_ALPHA).unwrap();
            let cloak = BOOL(1);
            DwmSetWindowAttribute(
                cloaked.0,
                DWMWA_CLOAK,
                (&raw const cloak).cast(),
                size_of::<BOOL>() as u32,
            )
            .unwrap();
        }

        for (name, window) in [
            ("hidden", hidden),
            ("minimized", minimized),
            ("tiny", tiny),
            ("desktop shell", shell),
            ("transparent tool", ghost),
            ("zero alpha", layered),
            ("cloaked", cloaked),
        ] {
            assert_eq!(visible_window_bounds(window.0, &monitors), None, "{name}");
        }
        let front_bounds = visible_window_bounds(front.0, &monitors).unwrap();
        let back_bounds = visible_window_bounds(back.0, &monitors).unwrap();
        assert_ne!(front_bounds, back_bounds);
        assert_eq!(
            visible_window_bounds(duplicate.0, &monitors),
            Some(back_bounds)
        );
        let actual: Vec<_> = detected_windows(&monitors)
            .iter()
            .map(|window| window.bounds)
            .filter(|bounds| *bounds == front_bounds || *bounds == back_bounds)
            .collect();
        assert_eq!(actual, [front_bounds, back_bounds]);
    }

    #[test]
    fn monitor_layout_requires_every_physical_frame() {
        let left = test_monitor(0x1234_0000_0005, -3000, 3000, 1800, 144);
        let right = test_monitor(0x4321_0000_0005, 0, 1920, 1080, 96);
        let frame = |monitor: ScreenMonitor| {
            ScreenFrame::new(
                monitor,
                vec![0; monitor.bounds.width as usize * monitor.bounds.height as usize * 4],
            )
            .unwrap()
        };
        let layout = [left, right];
        let cursor = ScreenPoint { x: -1, y: 10 };
        let snapshot =
            finish_capture(&layout, vec![frame(left), frame(right)], cursor, Vec::new()).unwrap();
        assert_eq!(
            snapshot
                .frames()
                .iter()
                .map(ScreenFrame::monitor)
                .collect::<Vec<_>>(),
            layout
        );
        assert_eq!(snapshot.cursor(), cursor);
        assert!(finish_capture(&layout, vec![frame(left)], cursor, Vec::new()).is_err());
        assert!(
            finish_capture(&layout, vec![frame(left), frame(left)], cursor, Vec::new()).is_err()
        );
        let resized = test_monitor(right.id, 0, 1280, 720, 96);
        assert!(
            finish_capture(
                &layout,
                vec![frame(left), frame(resized)],
                cursor,
                Vec::new()
            )
            .is_err()
        );
        assert!(ScreenFrame::new(right, vec![255; 12]).is_err());
    }

    #[test]
    #[ignore = "requires exclusive use of an interactive Windows desktop for twelve unsaved captures"]
    fn native_capture_reports_monitor_modes() {
        use std::fmt::{Debug, Write as _};
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};
        use windows::Win32::Graphics::Dxgi::{
            DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
            DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
        };
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

        struct DesktopTimings;
        impl Subscriber for DesktopTimings {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.is_event() && metadata.target() == "nianova_platform::windows::capture"
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                unreachable!("capture timing is emitted as events")
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                struct Fields(String);
                impl Visit for Fields {
                    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
                        write!(self.0, " {}={value:?}", field.name()).unwrap();
                    }
                }
                let mut values = Fields(String::new());
                event.record(&mut values);
                eprintln!("desktop stages{}", values.0);
            }
        }

        tracing::subscriber::set_global_default(DesktopTimings).unwrap();
        let (layout, _) = desktop_monitor_layout().unwrap();
        let targets = capture_targets(&layout).unwrap();
        let mut adapters = BTreeMap::new();
        for (target, adapter) in &targets {
            let key = adapter.as_raw() as usize;
            let next = adapters.len();
            let (adapter_index, _) = adapters
                .entry(key)
                .or_insert_with(|| (next, adapter.cast::<IDXGIAdapter3>()));
            eprintln!(
                "monitor {} {:?} DPI={} color={:?} WGC={:?} adapter={adapter_index}",
                target.monitor.id,
                target.monitor.bounds,
                target.monitor.dpi,
                target.color,
                target.color.formats().1
            );
        }
        let mut gpu_sampler = ProcessGpuSampler::start().unwrap();
        let mut report_resources = |label: &str| {
            let mut handles = 0;
            // SAFETY: The pseudo-handle identifies this process and does not require closing.
            let process = unsafe { GetCurrentProcess() };
            // SAFETY: The output count lives through the call on the current process.
            let counted = unsafe { GetProcessHandleCount(process, &mut handles) };
            assert_ne!(counted, 0, "failed to count current-process handles");
            let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let mut memory = PROCESS_MEMORY_COUNTERS_EX {
                cb: size,
                ..Default::default()
            };
            // SAFETY: Passing the extended structure size permits writing the private bytes.
            let measured = unsafe {
                K32GetProcessMemoryInfo(
                    process,
                    (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                    size,
                )
            };
            assert_ne!(measured, 0, "failed to read current-process CPU memory");
            eprintln!(
                "{label}: handles={handles} working_set_bytes={} private_bytes={}",
                memory.WorkingSetSize, memory.PrivateUsage
            );
            for (index, adapter) in adapters.values() {
                let usage = |group| {
                    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                    let adapter = adapter.as_ref().map_err(windows::core::Error::code)?;
                    // SAFETY: Node 0 is the adapter's primary node, and info is writable.
                    unsafe { adapter.QueryVideoMemoryInfo(0, group, &mut info) }
                        .map(|()| info.CurrentUsage)
                        .map_err(|error| error.code())
                };
                eprintln!(
                    "{label}: adapter={index} local_bytes={:?} nonlocal_bytes={:?}",
                    usage(DXGI_MEMORY_SEGMENT_GROUP_LOCAL),
                    usage(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL)
                );
            }
            let sampling = Instant::now();
            let [instances, dedicated, shared] = gpu_sampler.sample().unwrap();
            eprintln!(
                "{label}: Windows GPU pid={} instances={instances} dedicated_bytes={dedicated} shared_bytes={shared} sample_ms={}",
                std::process::id(),
                elapsed_ms(sampling.elapsed())
            );
        };
        report_resources("baseline");
        for cycle in 1..=12 {
            let started = Instant::now();
            eprintln!(
                "desktop capture {cycle}/12 start {:?}",
                std::time::SystemTime::now()
            );
            let snapshot = capture_desktop().unwrap();
            let elapsed = started.elapsed();
            assert_eq!(snapshot.frames().len(), layout.len());
            for (frame, (target, _)) in snapshot.frames().iter().zip(&targets) {
                let bounds = frame.monitor().bounds;
                assert_eq!(frame.monitor(), target.monitor);
                assert_eq!(
                    frame.rgba().len(),
                    bounds.checked_capture_pixels().unwrap() * 4
                );
                assert!(
                    frame
                        .rgba()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|pixel| pixel[3] == 255)
                );
            }
            drop(snapshot);
            eprintln!("desktop capture {cycle}/12 returned in {elapsed:?}");
            report_resources(&format!("after capture {cycle}"));
        }
        std::thread::sleep(Duration::from_secs(60));
        report_resources("60 seconds after capture 12");
    }

    #[test]
    fn monitor_layout_tracks_color_changes() {
        let monitor = test_monitor(10, -3000, 3000, 1800, 144);
        let start = [CaptureTarget {
            monitor,
            color: CaptureColor::Hdr {
                sdr_white_level: 2000,
            },
        }];
        assert!(validate_unchanged_targets(&start, &start).is_ok());
        let brighter = [CaptureTarget {
            monitor,
            color: CaptureColor::Hdr {
                sdr_white_level: 3000,
            },
        }];
        let sdr = [CaptureTarget {
            monitor,
            color: CaptureColor::AdvancedSdr,
        }];
        assert!(validate_unchanged_targets(&start, &brighter).is_err());
        assert!(validate_unchanged_targets(&start, &sdr).is_err());
        assert!(validate_unchanged_targets(&start, &[]).is_err());
    }
}
