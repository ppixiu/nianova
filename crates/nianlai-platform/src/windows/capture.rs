//! Windows Graphics Capture delivers a frozen frame for each physical display.

use std::collections::BTreeMap;
use std::mem::size_of;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use nianlai_ext_sdk::{
    MAX_CAPTURE_PIXELS, NianlaiError, Result, ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect,
    ScreenSnapshot,
};
use windows::Foundation::TypedEventHandler;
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
    E_NOINTERFACE, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HMODULE, LPARAM, LUID, POINT, RECT,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_FLAG_DO_NOT_WAIT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAS_STILL_DRAWING, IDXGIAdapter1,
    IDXGIDevice, IDXGIFactory1, IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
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
use windows::Win32::UI::WindowsAndMessaging::GetPhysicalCursorPos;
use windows::core::{BOOL, IInspectable, Interface, factory};

use super::capture_color::scrgb_fp16_to_srgb8;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(4);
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

    fn convert(self, bytes: &[u8], bounds: ScreenRect, row_pitch: usize) -> Result<Vec<u8>> {
        let white_level = match self {
            Self::Sdr => {
                let mut rgba = Vec::with_capacity(bounds.checked_capture_pixels()? * 4);
                let row_bytes = bounds.width as usize * 4;
                for row in 0..bounds.height as usize {
                    let start = row * row_pitch;
                    for pixel in bytes[start..start + row_bytes].as_chunks::<4>().0 {
                        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
                    }
                }
                return Ok(rgba);
            }
            Self::AdvancedSdr => REFERENCE_WHITE_LEVEL,
            Self::Hdr { sdr_white_level } => sdr_white_level,
        };
        scrgb_fp16_to_srgb8(bytes, bounds.width, bounds.height, row_pitch, white_level)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CaptureTarget {
    monitor: ScreenMonitor,
    color: CaptureColor,
}

fn win_error(context: &str, error: windows::core::Error) -> NianlaiError {
    NianlaiError::Platform(format!("{context}：{error}"))
}

fn desktop_changed() -> NianlaiError {
    NianlaiError::Platform("显示配置已改变，请重试截图".into())
}

fn timed_out() -> NianlaiError {
    NianlaiError::Platform("等待 Windows 截图超时，请重试".into())
}

struct ThreadDpi(DPI_AWARENESS_CONTEXT);

impl ThreadDpi {
    fn enter() -> Result<Self> {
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
        return Err(NianlaiError::Platform("没有可截图的显示器".into()));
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
            return Err(NianlaiError::InvalidInput(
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
                return Err(NianlaiError::Platform(
                    "无法确定 HDR 显示器的 SDR 白电平，请重试".into(),
                ));
            }
            white_level = Some(info.SDRWhiteLevel);
        }
        return white_level
            .map(|sdr_white_level| CaptureColor::Hdr { sdr_white_level })
            .ok_or_else(|| NianlaiError::Platform("找不到 HDR 显示器的活动连接，请重试".into()));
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

fn finish_capture(
    monitors: &[ScreenMonitor],
    frames: Vec<ScreenFrame>,
    cursor: ScreenPoint,
) -> Result<ScreenSnapshot> {
    if !frames
        .iter()
        .map(ScreenFrame::monitor)
        .eq(monitors.iter().copied())
    {
        return Err(desktop_changed());
    }
    ScreenSnapshot::new(frames, cursor)
}

struct CaptureDevice {
    native: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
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
            native.ok_or_else(|| NianlaiError::Platform("未取得截图 D3D11 设备".into()))?;
        let context =
            context.ok_or_else(|| NianlaiError::Platform("未取得截图 D3D11 上下文".into()))?;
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
        let winrt = inspectable
            .cast()
            .map_err(|err| win_error("无法读取截图 WinRT 设备", err))?;
        Ok(Self {
            native,
            context,
            winrt,
        })
    }

    fn read_frame(
        &self,
        frame: &Direct3D11CaptureFrame,
        target: CaptureTarget,
        deadline: Instant,
    ) -> Result<ScreenFrame> {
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
        let interop: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|err| win_error("无法读取截图 DXGI 表面", err))?;
        // SAFETY: The surface implements this COM bridge and exposes a D3D11 texture.
        let texture: ID3D11Texture2D =
            unsafe { interop.GetInterface() }.map_err(|err| win_error("无法读取截图纹理", err))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: desc is initialized and writable and texture lives for this call.
        unsafe { texture.GetDesc(&mut desc) };
        let (_, format, pixel_bytes) = target.color.formats();
        if desc.Format != format
            || desc.Width != bounds.width
            || desc.Height != bounds.height
            || desc.ArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
        {
            return Err(NianlaiError::Platform(
                "截图纹理格式或尺寸与显示器不符，请重试".into(),
            ));
        }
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
        let staging = staging.ok_or_else(|| NianlaiError::Platform("未取得截图读回纹理".into()))?;
        // SAFETY: Both textures belong to this device and have compatible subresources.
        unsafe { self.context.CopyResource(&staging, &texture) };
        let mapped = self.map_texture(&staging, deadline)?;
        let row_bytes = bounds.width as usize * pixel_bytes;
        let row_pitch = mapped.data.RowPitch as usize;
        let Some(len) = row_pitch
            .checked_mul(bounds.height as usize - 1)
            .and_then(|offset| offset.checked_add(row_bytes))
            .filter(|len| *len <= isize::MAX as usize && row_pitch >= row_bytes)
        else {
            return Err(NianlaiError::Platform("截图读回纹理步幅无效".into()));
        };
        if mapped.data.pData.is_null() {
            return Err(NianlaiError::Platform("截图读回纹理映射为空".into()));
        }
        // SAFETY: Map succeeded for the staging texture. Len ends at the last real pixel,
        // and the mapped storage remains readable until the MappedTexture guard drops.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.data.pData.cast::<u8>(), len) };
        ScreenFrame::new(
            target.monitor,
            target.color.convert(bytes, bounds, row_pitch)?,
        )
    }

    fn map_texture<'a>(
        &'a self,
        texture: &'a ID3D11Texture2D,
        deadline: Instant,
    ) -> Result<MappedTexture<'a>> {
        let mut data = D3D11_MAPPED_SUBRESOURCE::default();
        loop {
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
                    return Ok(MappedTexture {
                        context: &self.context,
                        texture,
                        data,
                    });
                }
                Err(err) if err.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                    std::thread::sleep(MAP_RETRY)
                }
                Err(err) => return Err(win_error("无法映射截图读回纹理", err)),
            }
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

struct PendingCapture {
    pool: Direct3D11CaptureFramePool,
    session: Option<GraphicsCaptureSession>,
    token: Option<i64>,
    ready: Receiver<windows::core::Result<Direct3D11CaptureFrame>>,
    device: CaptureDevice,
    target: CaptureTarget,
}

impl PendingCapture {
    fn start(
        target: CaptureTarget,
        adapter: &IDXGIAdapter1,
        interop: &IGraphicsCaptureItemInterop,
    ) -> Result<Self> {
        let device = CaptureDevice::new(adapter)?;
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
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&device.winrt, pixel_format, 1, size)
                .map_err(|err| win_error("无法创建截图帧池", err))?;
        let (notify, ready) = sync_channel(1);
        let mut capture = Self {
            pool,
            ready,
            device,
            target,
            session: None,
            token: None,
        };
        let first_frame = AtomicBool::new(false);
        let event =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                if !first_frame.swap(true, Ordering::AcqRel) {
                    // Acquire the first frame on its producing thread. Holding it here
                    // prevents a slower display's readback from shifting another screen's moment.
                    let _ = notify.try_send(
                        pool.ok()
                            .and_then(Direct3D11CaptureFramePool::TryGetNextFrame),
                    );
                }
                Ok(())
            });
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
        session
            .StartCapture()
            .map_err(|err| win_error("无法开始 Windows 截图", err))?;
        Ok(capture)
    }

    fn finish(self, deadline: Instant) -> Result<ScreenFrame> {
        let frame = self
            .ready
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| timed_out())?
            .map_err(|err| win_error("无法取得冻结截图帧", err))?;
        let result = self
            .device
            .read_frame(&frame, self.target, Instant::now() + READBACK_TIMEOUT);
        let _ = frame.Close();
        result
    }
}

impl Drop for PendingCapture {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        if let Some(session) = self.session.take() {
            let _ = session.Close();
        }
        let _ = self.pool.Close();
    }
}

pub(crate) fn capture_desktop() -> Result<ScreenSnapshot> {
    // Run on a dedicated short-lived OS thread so RoInitialize(RO_INIT_MULTITHREADED)
    // and SetThreadDpiAwarenessContext never collide with STA pool threads (RPC_E_CHANGED_MODE).
    let handle = std::thread::Builder::new()
        .name("nianlai-wgc-capture".into())
        .spawn(capture_desktop_on_mta_thread)
        .map_err(|err| NianlaiError::Platform(format!("无法启动截图采集线程：{err}")))?;
    handle
        .join()
        .map_err(|_| NianlaiError::Platform("截图采集线程异常中止，请重试".into()))?
}

fn capture_desktop_on_mta_thread() -> Result<ScreenSnapshot> {
    let _dpi = ThreadDpi::enter()?;
    let _apartment = WinRtApartment::enter()?;
    if !GraphicsCaptureSession::IsSupported()
        .map_err(|err| win_error("无法检测 Windows 截图功能", err))?
    {
        return Err(NianlaiError::Platform(
            "当前 Windows 设备不支持 Windows Graphics Capture".into(),
        ));
    }
    let monitors = monitor_layout()?;
    let cursor = pointer_position()?;
    let targets = capture_targets(&monitors)?;
    let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()
        .map_err(|err| win_error("无法初始化 Windows 显示器截图接口", err))?;
    // Flush two compositor frames after hiding Nianlai windows so closing/fading popups vanish cleanly.
    // SAFETY: DwmFlush takes no pointers and runs on the capture worker after windows are hidden.
    unsafe { DwmFlush() }.map_err(|err| win_error("等待桌面完成重绘失败", err))?;
    let _ = unsafe { DwmFlush() };
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let mut pending = Vec::with_capacity(targets.len());
    for (target, adapter) in &targets {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        pending.push(PendingCapture::start(*target, adapter, &interop)?);
    }
    let frames = pending
        .into_iter()
        .map(|capture| capture.finish(deadline))
        .collect::<Result<Vec<_>>>()?;
    let before = targets
        .into_iter()
        .map(|(target, _)| target)
        .collect::<Vec<_>>();
    let after = capture_targets(&monitor_layout()?)?
        .into_iter()
        .map(|(target, _)| target)
        .collect::<Vec<_>>();
    validate_unchanged_targets(&before, &after)?;
    finish_capture(&monitors, frames, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let snapshot = finish_capture(&layout, vec![frame(left), frame(right)], cursor).unwrap();
        assert_eq!(
            snapshot
                .frames()
                .iter()
                .map(ScreenFrame::monitor)
                .collect::<Vec<_>>(),
            layout
        );
        assert_eq!(snapshot.cursor(), cursor);
        assert!(finish_capture(&layout, vec![frame(left)], cursor).is_err());
        assert!(finish_capture(&layout, vec![frame(left), frame(left)], cursor).is_err());
        let resized = test_monitor(right.id, 0, 1280, 720, 96);
        assert!(finish_capture(&layout, vec![frame(left), frame(resized)], cursor).is_err());
        assert!(ScreenFrame::new(right, vec![255; 12]).is_err());
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and captures one frame without saving it"]
    fn native_capture_reports_monitor_modes() {
        let (layout, _) = desktop_monitor_layout().unwrap();
        let targets = capture_targets(&layout).unwrap();
        let snapshot = capture_desktop().unwrap();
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
            eprintln!(
                "monitor {} {:?} DPI={} color={:?} WGC={:?}",
                target.monitor.id,
                bounds,
                target.monitor.dpi,
                target.color,
                target.color.formats().1
            );
        }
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
