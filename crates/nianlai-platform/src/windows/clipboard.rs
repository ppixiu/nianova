//! Native Windows clipboard backend using Win32 DataExchange, Memory, Shell, and SendInput.

use std::ffi::{OsString, c_void};
use std::io::Cursor;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Once, mpsc};
use std::thread;
use std::time::Duration;

use image::{ImageFormat, ImageReader, Limits, RgbaImage};
use nianlai_ext_sdk::{NianlaiError, Result};
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Foundation::{GetLastError, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BI_BITFIELDS, BI_RGB};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
    GetClipboardData, GetClipboardFormatNameW, GetClipboardSequenceNumber, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VK_CONTROL, VK_LMENU, VK_MENU, VK_RMENU, VK_V,
};
use windows_sys::Win32::UI::Shell::{DROPFILES, DragQueryFileW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetForegroundWindow, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetWindowLongPtrW, TranslateMessage,
    WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WNDCLASSEXW,
};

use crate::thumbnail::encode_rgba_png;
use crate::traits::{
    ClipboardBackend, ClipboardListenerGuard, ClipboardPayload, ClipboardReadOutcome,
};
use crate::windows::to_wide_null;

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

const MAX_DIM: u32 = 16_384;
const MAX_ALLOC_BYTES: usize = 64 * 1024 * 1024;
const OPEN_CLIPBOARD_RETRIES: usize = 5;
const OPEN_CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(15);
const PASTE_FOCUS_DELAY: Duration = Duration::from_millis(60);
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
const BITMAPINFOHEADER_SIZE: usize = 40;
const DROPFILES_HEADER_SIZE: usize = 20;

const FORMAT_EXCLUDE_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
const FORMAT_VIEWER_IGNORE: &str = "Clipboard Viewer Ignore";
const FORMAT_CAN_INCLUDE_HISTORY: &str = "CanIncludeInClipboardHistory";
const FORMAT_PNG: &str = "PNG";
const FORMAT_PREFERRED_DROP_EFFECT: &str = "Preferred DropEffect";
const DROPEFFECT_COPY: u32 = 1;
const OWNER_WINDOW_CLASS: &str = "NianlaiClipboardOwnerWindow";

/// Encodes `DROPEFFECT_COPY` (1) as a little-endian DWORD for `"Preferred DropEffect"`.
pub(crate) fn encode_drop_effect_copy() -> [u8; 4] {
    DROPEFFECT_COPY.to_le_bytes()
}

/// Native Windows implementation of [`ClipboardBackend`].
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsClipboard;

struct MessageWindowGuard {
    hwnd: HWND,
}

impl MessageWindowGuard {
    fn create() -> Option<Self> {
        static OWNER_CLASS_REGISTERED: Once = Once::new();
        static OWNER_CLASS_OK: AtomicBool = AtomicBool::new(false);

        let class_name = to_wide_null(OWNER_WINDOW_CLASS).ok()?;
        OWNER_CLASS_REGISTERED.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: ptr::null_mut(),
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            // SAFETY: `wc` is initialized and `class_name` lives through the call.
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom != 0 {
                OWNER_CLASS_OK.store(true, Ordering::Release);
            } else {
                let err = unsafe { GetLastError() };
                if err == ERROR_CLASS_ALREADY_EXISTS {
                    OWNER_CLASS_OK.store(true, Ordering::Release);
                } else {
                    eprintln!(
                        "nianlai-platform: RegisterClassExW failed for clipboard owner window (error {err}); falling back to null HWND"
                    );
                }
            }
        });

        if !OWNER_CLASS_OK.load(Ordering::Acquire) {
            return None;
        }

        // SAFETY: Creates a hidden message-only window owned by the current thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            let err = unsafe { GetLastError() };
            eprintln!(
                "nianlai-platform: CreateWindowExW(HWND_MESSAGE) failed for clipboard owner window (error {err}); falling back to null HWND"
            );
            return None;
        }
        Some(Self { hwnd })
    }
}

impl Drop for MessageWindowGuard {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            // SAFETY: `self.hwnd` was created on this thread and is destroyed after `CloseClipboard`.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open() -> Result<Self> {
        Self::open_with(ptr::null_mut())
    }

    fn open_with(owner: HWND) -> Result<Self> {
        for attempt in 0..OPEN_CLIPBOARD_RETRIES {
            // SAFETY: `owner` is either null (read/fallback) or a live message-only window on this thread.
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(Self);
            }
            if attempt + 1 < OPEN_CLIPBOARD_RETRIES {
                thread::sleep(OPEN_CLIPBOARD_RETRY_DELAY);
            }
        }
        let err = unsafe { GetLastError() };
        Err(NianlaiError::Platform(format!(
            "OpenClipboard failed after {OPEN_CLIPBOARD_RETRIES} attempts (error {err})"
        )))
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: `OpenClipboardGuard` is only constructed after a successful `OpenClipboard`.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct GlobalLockGuard {
    handle: HGLOBAL,
    ptr: *mut c_void,
    size: usize,
}

impl GlobalLockGuard {
    fn lock(handle: HGLOBAL) -> Option<Self> {
        if handle.is_null() {
            return None;
        }
        // SAFETY: Caller supplies a valid movable global memory handle.
        let size = unsafe { GlobalSize(handle) };
        let ptr = unsafe { GlobalLock(handle) };
        if ptr.is_null() {
            return None;
        }
        Some(Self { handle, ptr, size })
    }

    fn as_bytes(&self) -> &[u8] {
        if self.size == 0 {
            &[]
        } else {
            // SAFETY: `self.ptr` is locked and valid for `self.size` bytes until `Drop`.
            unsafe { slice::from_raw_parts(self.ptr.cast::<u8>(), self.size) }
        }
    }

    fn as_mut_bytes(&mut self, len: usize) -> &mut [u8] {
        debug_assert!(len <= self.size);
        if len == 0 {
            &mut []
        } else {
            // SAFETY: `self.ptr` is locked, uniquely held by `&mut self`, and valid for `len <= self.size` bytes.
            unsafe { slice::from_raw_parts_mut(self.ptr.cast::<u8>(), len) }
        }
    }
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was locked successfully in `GlobalLockGuard::lock`.
        unsafe {
            let _ = GlobalUnlock(self.handle);
        }
    }
}

struct ListenerState {
    on_change: Box<dyn Fn(u32) + Send + Sync>,
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Option<i32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Checks whether an enumerated set of `(format_name, optional_dword_payload)` pairs
/// instructs clipboard history tools to skip the current item.
///
/// Format names are matched case-sensitively per Microsoft specification.
/// `CanUploadToCloudClipboard = 0` is intentionally allowed.
pub(crate) fn is_sensitive_format_set(formats: &[(&str, Option<u32>)]) -> bool {
    formats.iter().any(|&(name, dword)| {
        name == FORMAT_EXCLUDE_MONITOR
            || name == FORMAT_VIEWER_IGNORE
            || (name == FORMAT_CAN_INCLUDE_HISTORY && dword == Some(0))
    })
}

fn decode_png_checked(png_bytes: &[u8]) -> Result<RgbaImage> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_ALLOC_BYTES {
        return Err(NianlaiError::InvalidInput(
            "PNG payload is empty or exceeds allocation limit".into(),
        ));
    }
    let mut reader = ImageReader::with_format(Cursor::new(png_bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIM);
    limits.max_image_height = Some(MAX_DIM);
    limits.max_alloc = Some(MAX_ALLOC_BYTES as u64);
    reader.limits(limits);

    let img = reader
        .decode()
        .map_err(|err| NianlaiError::InvalidInput(format!("invalid PNG payload: {err}")))?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return Err(NianlaiError::InvalidInput(format!(
            "PNG dimensions out of bounds: {w}x{h}"
        )));
    }
    Ok(rgba)
}

fn extract_masked_u8(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let raw = (pixel & mask) >> shift;
    let max_val = mask >> shift;
    if max_val == 255 {
        raw as u8
    } else if max_val == 0 {
        0
    } else {
        ((u64::from(raw) * 255 + u64::from(max_val) / 2) / u64::from(max_val)).min(255) as u8
    }
}

/// Parses a 24-bit or 32-bit `BI_RGB`/`BI_BITFIELDS` Windows DIB (`CF_DIB` or `CF_DIBV5`)
/// into PNG bytes and `(width, height)`.
pub(crate) fn parse_dib_to_png(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let header_size = read_u32_le(bytes, 0)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB buffer smaller than header".into()))?
        as usize;
    if header_size < BITMAPINFOHEADER_SIZE || header_size > bytes.len() {
        return Err(NianlaiError::InvalidInput(format!(
            "invalid DIB header size: {header_size}"
        )));
    }

    let width_i32 = read_i32_le(bytes, 4)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB missing width".into()))?;
    let height_i32 = read_i32_le(bytes, 8)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB missing height".into()))?;
    if width_i32 <= 0 || height_i32 == 0 || height_i32 == i32::MIN {
        return Err(NianlaiError::InvalidInput(format!(
            "invalid DIB dimensions: {width_i32}x{height_i32}"
        )));
    }

    let width = width_i32 as u32;
    let top_down = height_i32 < 0;
    let height = height_i32.unsigned_abs();
    if width > MAX_DIM || height > MAX_DIM {
        return Err(NianlaiError::InvalidInput(format!(
            "DIB dimensions exceed {MAX_DIM}: {width}x{height}"
        )));
    }

    let bit_count = read_u16_le(bytes, 14)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB missing bit count".into()))?;
    let compression = read_u32_le(bytes, 16)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB missing compression".into()))?;
    let clr_used = read_u32_le(bytes, 32).unwrap_or(0) as usize;

    if !matches!(bit_count, 24 | 32) {
        return Err(NianlaiError::Platform(format!(
            "unsupported DIB bit depth: {bit_count}"
        )));
    }
    if compression != BI_RGB && compression != BI_BITFIELDS {
        return Err(NianlaiError::Platform(format!(
            "unsupported DIB compression: {compression}"
        )));
    }
    if bit_count == 24 && compression != BI_RGB {
        return Err(NianlaiError::InvalidInput(
            "24-bit DIB must use BI_RGB compression".into(),
        ));
    }

    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| NianlaiError::InvalidInput("DIB pixel buffer size overflow".into()))?;
    if rgba_len > MAX_ALLOC_BYTES {
        return Err(NianlaiError::InvalidInput(format!(
            "DIB allocation exceeds limit: {rgba_len} bytes"
        )));
    }

    let mut pixel_offset = header_size;
    let masks = if compression == BI_BITFIELDS {
        let (r_mask, g_mask, b_mask, a_mask) = if header_size == BITMAPINFOHEADER_SIZE {
            let r = read_u32_le(bytes, BITMAPINFOHEADER_SIZE)
                .ok_or_else(|| NianlaiError::InvalidInput("DIB missing red mask".into()))?;
            let g = read_u32_le(bytes, BITMAPINFOHEADER_SIZE + 4)
                .ok_or_else(|| NianlaiError::InvalidInput("DIB missing green mask".into()))?;
            let b = read_u32_le(bytes, BITMAPINFOHEADER_SIZE + 8)
                .ok_or_else(|| NianlaiError::InvalidInput("DIB missing blue mask".into()))?;
            pixel_offset = pixel_offset
                .checked_add(12)
                .ok_or_else(|| NianlaiError::InvalidInput("DIB mask offset overflow".into()))?;
            (r, g, b, 0)
        } else if header_size >= 52 {
            let r = read_u32_le(bytes, 40)
                .ok_or_else(|| NianlaiError::InvalidInput("DIB missing red mask".into()))?;
            let g = read_u32_le(bytes, 44)
                .ok_or_else(|| NianlaiError::InvalidInput("DIB missing green mask".into()))?;
            let b = read_u32_le(bytes, 48)
                .ok_or_else(|| NianlaiError::InvalidInput("DIB missing blue mask".into()))?;
            let a = if header_size >= 56 {
                read_u32_le(bytes, 52).unwrap_or(0)
            } else {
                0
            };
            (r, g, b, a)
        } else {
            return Err(NianlaiError::InvalidInput(format!(
                "unsupported BI_BITFIELDS header size: {header_size}"
            )));
        };
        if r_mask == 0 || g_mask == 0 || b_mask == 0 {
            return Err(NianlaiError::InvalidInput(
                "DIB BI_BITFIELDS has zero RGB mask".into(),
            ));
        }
        Some((r_mask, g_mask, b_mask, a_mask))
    } else {
        None
    };

    if clr_used > 0 {
        let palette_bytes = clr_used
            .checked_mul(4)
            .ok_or_else(|| NianlaiError::InvalidInput("DIB palette size overflow".into()))?;
        pixel_offset = pixel_offset
            .checked_add(palette_bytes)
            .ok_or_else(|| NianlaiError::InvalidInput("DIB palette offset overflow".into()))?;
    }

    let bytes_per_pixel = usize::from(bit_count / 8);
    let raw_row_bytes = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB row byte overflow".into()))?;
    let stride = (raw_row_bytes + 3) & !3;
    let required_pixels = stride
        .checked_mul(height as usize)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB image size overflow".into()))?;
    let total_required = pixel_offset
        .checked_add(required_pixels)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB total size overflow".into()))?;
    if total_required > bytes.len() {
        return Err(NianlaiError::InvalidInput(format!(
            "DIB buffer truncated: need {total_required} bytes, got {}",
            bytes.len()
        )));
    }

    let pixel_data = &bytes[pixel_offset..total_required];
    let mut rgba = vec![0u8; rgba_len];
    let w_usize = width as usize;
    let h_usize = height as usize;
    let mut has_nonzero_alpha = false;

    for dst_y in 0..h_usize {
        let src_y = if top_down { dst_y } else { h_usize - 1 - dst_y };
        let src_row = &pixel_data[src_y * stride..src_y * stride + raw_row_bytes];
        let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];

        match (bit_count, masks) {
            (24, _) => {
                for x in 0..w_usize {
                    let s = x * 3;
                    let d = x * 4;
                    dst_row[d] = src_row[s + 2];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s];
                    dst_row[d + 3] = 255;
                }
                has_nonzero_alpha = true;
            }
            (32, None) => {
                for x in 0..w_usize {
                    let s = x * 4;
                    let a = src_row[s + 3];
                    if a != 0 {
                        has_nonzero_alpha = true;
                    }
                    dst_row[s] = src_row[s + 2];
                    dst_row[s + 1] = src_row[s + 1];
                    dst_row[s + 2] = src_row[s];
                    dst_row[s + 3] = a;
                }
            }
            (32, Some((r_mask, g_mask, b_mask, a_mask))) => {
                for x in 0..w_usize {
                    let s = x * 4;
                    let px = u32::from_le_bytes([
                        src_row[s],
                        src_row[s + 1],
                        src_row[s + 2],
                        src_row[s + 3],
                    ]);
                    let a = if a_mask == 0 {
                        255
                    } else {
                        extract_masked_u8(px, a_mask)
                    };
                    if a != 0 {
                        has_nonzero_alpha = true;
                    }
                    dst_row[s] = extract_masked_u8(px, r_mask);
                    dst_row[s + 1] = extract_masked_u8(px, g_mask);
                    dst_row[s + 2] = extract_masked_u8(px, b_mask);
                    dst_row[s + 3] = a;
                }
            }
            _ => unreachable!("bit_count validated above"),
        }
    }

    if !has_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    let img = RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| NianlaiError::Platform("failed to build RGBA image from DIB".into()))?;
    let png = encode_rgba_png(&img)?;
    Ok((png, width, height))
}

/// Encodes PNG bytes into a bottom-up 32-bit `BI_RGB` `CF_DIB` byte buffer.
pub(crate) fn encode_png_to_dib_bytes(png_bytes: &[u8]) -> Result<Vec<u8>> {
    let rgba = decode_png_checked(png_bytes)?;
    let (width, height) = rgba.dimensions();
    let w_usize = width as usize;
    let h_usize = height as usize;
    let pixel_bytes = w_usize
        .checked_mul(h_usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| NianlaiError::InvalidInput("DIB output size overflow".into()))?;
    let total_bytes = BITMAPINFOHEADER_SIZE
        .checked_add(pixel_bytes)
        .ok_or_else(|| NianlaiError::InvalidInput("DIB output total size overflow".into()))?;
    if total_bytes > MAX_ALLOC_BYTES {
        return Err(NianlaiError::InvalidInput(format!(
            "encoded DIB exceeds limit: {total_bytes} bytes"
        )));
    }

    let mut out = vec![0u8; total_bytes];
    // BITMAPINFOHEADER (40 bytes), positive biHeight => bottom-up BGRA.
    out[0..4].copy_from_slice(&(BITMAPINFOHEADER_SIZE as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    out[8..12].copy_from_slice(&(height as i32).to_le_bytes());
    out[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
    out[14..16].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
    out[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
    out[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());

    let raw = rgba.as_raw();
    let row_bytes = w_usize * 4;
    for dst_y in 0..h_usize {
        let src_y = h_usize - 1 - dst_y;
        let src_row = &raw[src_y * row_bytes..(src_y + 1) * row_bytes];
        let dst_off = BITMAPINFOHEADER_SIZE + dst_y * row_bytes;
        let dst_row = &mut out[dst_off..dst_off + row_bytes];
        for x in 0..w_usize {
            let i = x * 4;
            dst_row[i] = src_row[i + 2];
            dst_row[i + 1] = src_row[i + 1];
            dst_row[i + 2] = src_row[i];
            dst_row[i + 3] = src_row[i + 3];
        }
    }
    Ok(out)
}

/// Encodes file paths into a Unicode `DROPFILES` (`CF_HDROP`) buffer.
pub(crate) fn encode_dropfiles_bytes(paths: &[PathBuf]) -> Result<Vec<u8>> {
    debug_assert_eq!(size_of::<DROPFILES>(), DROPFILES_HEADER_SIZE);
    if paths.is_empty() {
        return Err(NianlaiError::InvalidInput(
            "CF_HDROP path list cannot be empty".into(),
        ));
    }

    let mut out = vec![0u8; DROPFILES_HEADER_SIZE];
    out[0..4].copy_from_slice(&(DROPFILES_HEADER_SIZE as u32).to_le_bytes()); // pFiles
    out[16..20].copy_from_slice(&1i32.to_le_bytes()); // fWide = TRUE

    for path in paths {
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.is_empty() {
            return Err(NianlaiError::InvalidInput(
                "CF_HDROP path entry cannot be empty".into(),
            ));
        }
        if wide.contains(&0) {
            return Err(NianlaiError::InvalidInput(format!(
                "CF_HDROP path contains embedded NUL: {}",
                path.display()
            )));
        }
        for unit in wide {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
        if out.len() > MAX_ALLOC_BYTES {
            return Err(NianlaiError::InvalidInput(
                "CF_HDROP buffer exceeds allocation limit".into(),
            ));
        }
    }
    // Final NUL terminator to close the double-NUL-terminated list.
    out.extend_from_slice(&0u16.to_le_bytes());
    if out.len() > MAX_ALLOC_BYTES {
        return Err(NianlaiError::InvalidInput(
            "CF_HDROP buffer exceeds allocation limit".into(),
        ));
    }
    Ok(out)
}

/// Parses a Unicode `DROPFILES` (`CF_HDROP`) buffer into file paths.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_dropfiles_bytes(bytes: &[u8]) -> Result<Vec<PathBuf>> {
    let p_files = read_u32_le(bytes, 0)
        .ok_or_else(|| NianlaiError::InvalidInput("DROPFILES buffer too short".into()))?
        as usize;
    let f_wide = read_i32_le(bytes, 16)
        .ok_or_else(|| NianlaiError::InvalidInput("DROPFILES header truncated".into()))?;
    if p_files < DROPFILES_HEADER_SIZE || p_files > bytes.len() {
        return Err(NianlaiError::InvalidInput(format!(
            "invalid DROPFILES pFiles offset: {p_files}"
        )));
    }
    if f_wide == 0 {
        return Err(NianlaiError::Platform(
            "non-Unicode DROPFILES buffer is not supported".into(),
        ));
    }

    let units: Vec<u16> = bytes[p_files..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let mut paths = Vec::new();
    let mut start = 0usize;
    while start < units.len() {
        let Some(rel_end) = units[start..].iter().position(|&u| u == 0) else {
            break;
        };
        if rel_end == 0 {
            break;
        }
        paths.push(PathBuf::from(OsString::from_wide(
            &units[start..start + rel_end],
        )));
        start += rel_end + 1;
    }
    Ok(paths)
}

fn read_global_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
    // SAFETY: Caller holds an active `OpenClipboardGuard`.
    let handle = unsafe { GetClipboardData(format) };
    let guard = GlobalLockGuard::lock(handle)?;
    if guard.size == 0 || guard.size > max_bytes {
        return None;
    }
    Some(guard.as_bytes().to_vec())
}

fn write_global_bytes(format: u32, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_ALLOC_BYTES {
        return Err(NianlaiError::InvalidInput(
            "clipboard write payload empty or exceeds allocation limit".into(),
        ));
    }
    // SAFETY: Allocating movable global memory for `SetClipboardData`.
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
    if hmem.is_null() {
        return Err(NianlaiError::Platform(format!(
            "GlobalAlloc failed for {} bytes",
            bytes.len()
        )));
    }

    let copy_ok = if let Some(mut guard) = GlobalLockGuard::lock(hmem) {
        guard.as_mut_bytes(bytes.len()).copy_from_slice(bytes);
        true
    } else {
        false
    };
    if !copy_ok {
        // SAFETY: `SetClipboardData` has not taken ownership of `hmem`.
        unsafe {
            let _ = GlobalFree(hmem);
        }
        return Err(NianlaiError::Platform("GlobalLock failed".into()));
    }

    // SAFETY: `guard` has been dropped (memory unlocked) and caller holds `OpenClipboardGuard`.
    let result = unsafe { SetClipboardData(format, hmem) };
    if result.is_null() {
        let err = unsafe { GetLastError() };
        // SAFETY: `SetClipboardData` failed, so caller still owns `hmem` and must free it.
        unsafe {
            let _ = GlobalFree(hmem);
        }
        return Err(NianlaiError::Platform(format!(
            "SetClipboardData failed for format {format} (error {err})"
        )));
    }
    // Ownership transferred to the OS; do NOT call GlobalFree on `hmem`.
    Ok(())
}

fn register_format(name: &str) -> Result<u32> {
    let wide = to_wide_null(name)?;
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let fmt = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
    if fmt == 0 {
        let err = unsafe { GetLastError() };
        return Err(NianlaiError::Platform(format!(
            "RegisterClipboardFormatW failed for {name:?} (error {err})"
        )));
    }
    Ok(fmt)
}

fn read_hdrop_paths() -> Option<Vec<PathBuf>> {
    // SAFETY: Caller holds an active `OpenClipboardGuard`.
    let hdrop = unsafe { GetClipboardData(CF_HDROP) };
    if hdrop.is_null() {
        return None;
    }
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, ptr::null_mut(), 0) };
    if count == 0 {
        return None;
    }
    let mut paths = Vec::with_capacity((count as usize).min(256));
    for idx in 0..count {
        let len = unsafe { DragQueryFileW(hdrop, idx, ptr::null_mut(), 0) };
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let written = unsafe { DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), len + 1) };
        if written == 0 {
            continue;
        }
        buf.truncate(written as usize);
        paths.push(PathBuf::from(OsString::from_wide(&buf)));
    }
    (!paths.is_empty()).then_some(paths)
}

fn read_unicode_text() -> Option<String> {
    let bytes = read_global_bytes(CF_UNICODETEXT, MAX_ALLOC_BYTES)?;
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for &chunk in bytes.as_chunks::<2>().0 {
        let u = u16::from_le_bytes(chunk);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    Some(String::from_utf16_lossy(&units))
}

fn key_input(vk: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

unsafe extern "system" fn listener_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            // SAFETY: `GWLP_USERDATA` points to a live `ListenerState` until after the message loop exits.
            let state_ptr =
                unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ListenerState;
            if !state_ptr.is_null() {
                let seq = unsafe { GetClipboardSequenceNumber() };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    unsafe { ((*state_ptr).on_change)(seq) };
                }));
            }
            0
        }
        WM_CLOSE => {
            // SAFETY: Removing listener and destroying our own message-only window.
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: Exits this listener thread's `GetMessageW` loop.
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

impl ClipboardBackend for WindowsClipboard {
    fn sequence_number(&self) -> u32 {
        // SAFETY: `GetClipboardSequenceNumber` is thread-safe and requires no open clipboard.
        unsafe { GetClipboardSequenceNumber() }
    }

    fn read(&self) -> Result<ClipboardReadOutcome> {
        let _guard = OpenClipboardGuard::open()?;
        let sequence = unsafe { GetClipboardSequenceNumber() };

        let mut format_records: Vec<(String, Option<u32>)> = Vec::new();
        let mut has_any = false;
        let mut has_hdrop = false;
        let mut has_dibv5 = false;
        let mut has_dib = false;
        let mut has_text = false;
        let mut png_format_id: Option<u32> = None;

        let mut fmt = unsafe { EnumClipboardFormats(0) };
        while fmt != 0 {
            has_any = true;
            match fmt {
                CF_HDROP => has_hdrop = true,
                CF_DIBV5 => has_dibv5 = true,
                CF_DIB => has_dib = true,
                CF_UNICODETEXT => has_text = true,
                _ => {
                    let mut name_buf = [0u16; 256];
                    let len = unsafe {
                        GetClipboardFormatNameW(fmt, name_buf.as_mut_ptr(), name_buf.len() as i32)
                    };
                    if len > 0 {
                        let name = String::from_utf16_lossy(&name_buf[..len as usize]);
                        if name == FORMAT_PNG {
                            png_format_id = Some(fmt);
                        }
                        let dword = if name == FORMAT_CAN_INCLUDE_HISTORY {
                            read_global_bytes(fmt, 64).and_then(|b| read_u32_le(&b, 0))
                        } else {
                            None
                        };
                        format_records.push((name, dword));
                    }
                }
            }
            fmt = unsafe { EnumClipboardFormats(fmt) };
        }

        if !has_any {
            return Ok(ClipboardReadOutcome::Empty);
        }

        let borrowed: Vec<(&str, Option<u32>)> = format_records
            .iter()
            .map(|(name, dword)| (name.as_str(), *dword))
            .collect();
        if is_sensitive_format_set(&borrowed) {
            return Ok(ClipboardReadOutcome::SensitiveSkipped);
        }

        // 1. CF_HDROP (skip empty lists)
        if has_hdrop && let Some(paths) = read_hdrop_paths() {
            return Ok(ClipboardReadOutcome::Content {
                payload: ClipboardPayload::Files(paths),
                sequence,
            });
        }

        // 2. Registered "PNG" format or CF_DIBV5 / CF_DIB
        if let Some(png_fmt) = png_format_id
            && let Some(png_bytes) = read_global_bytes(png_fmt, MAX_ALLOC_BYTES)
            && let Ok(rgba) = decode_png_checked(&png_bytes)
        {
            let (width, height) = rgba.dimensions();
            return Ok(ClipboardReadOutcome::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes,
                    width,
                    height,
                },
                sequence,
            });
        }
        if has_dibv5
            && let Some(dib_bytes) = read_global_bytes(CF_DIBV5, MAX_ALLOC_BYTES)
            && let Ok((png_bytes, width, height)) = parse_dib_to_png(&dib_bytes)
        {
            return Ok(ClipboardReadOutcome::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes,
                    width,
                    height,
                },
                sequence,
            });
        }
        if has_dib
            && let Some(dib_bytes) = read_global_bytes(CF_DIB, MAX_ALLOC_BYTES)
            && let Ok((png_bytes, width, height)) = parse_dib_to_png(&dib_bytes)
        {
            return Ok(ClipboardReadOutcome::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes,
                    width,
                    height,
                },
                sequence,
            });
        }

        // 3. CF_UNICODETEXT
        if has_text {
            return match read_unicode_text() {
                Some(text) if !text.is_empty() => Ok(ClipboardReadOutcome::Content {
                    payload: ClipboardPayload::Text(text),
                    sequence,
                }),
                _ => Ok(ClipboardReadOutcome::Empty),
            };
        }

        Ok(ClipboardReadOutcome::Unsupported)
    }

    fn write(&self, payload: &ClipboardPayload) -> Result<u32> {
        // Validate and serialize before emptying the user's clipboard.
        enum Prepared {
            Text(Vec<u8>),
            Image {
                dib_bytes: Vec<u8>,
                png_bytes: Vec<u8>,
                png_format: u32,
            },
            Files {
                drop_bytes: Vec<u8>,
                drop_effect_format: Option<u32>,
            },
        }

        let prepared = match payload {
            ClipboardPayload::Text(text) => {
                let wide = to_wide_null(text)?;
                let mut bytes = Vec::with_capacity(wide.len() * 2);
                for u in wide {
                    bytes.extend_from_slice(&u.to_le_bytes());
                }
                Prepared::Text(bytes)
            }
            ClipboardPayload::ImagePng { png_bytes, .. } => {
                let dib_bytes = encode_png_to_dib_bytes(png_bytes)?;
                let png_format = register_format(FORMAT_PNG)?;
                Prepared::Image {
                    dib_bytes,
                    png_bytes: png_bytes.clone(),
                    png_format,
                }
            }
            ClipboardPayload::Files(paths) => {
                let drop_bytes = encode_dropfiles_bytes(paths)?;
                let drop_effect_format = match register_format(FORMAT_PREFERRED_DROP_EFFECT) {
                    Ok(fmt) => Some(fmt),
                    Err(err) => {
                        eprintln!(
                            "nianlai-platform: RegisterClipboardFormatW failed for Preferred DropEffect ({err}); continuing with CF_HDROP only"
                        );
                        None
                    }
                };
                Prepared::Files {
                    drop_bytes,
                    drop_effect_format,
                }
            }
        };

        {
            // Declare owner before OpenClipboardGuard so CloseClipboard runs before DestroyWindow.
            let _owner = MessageWindowGuard::create();
            let owner_hwnd = _owner.as_ref().map_or(ptr::null_mut(), |g| g.hwnd);
            let _guard = OpenClipboardGuard::open_with(owner_hwnd)?;
            if unsafe { EmptyClipboard() } == 0 {
                let err = unsafe { GetLastError() };
                return Err(NianlaiError::Platform(format!(
                    "EmptyClipboard failed (error {err})"
                )));
            }
            match prepared {
                Prepared::Text(bytes) => write_global_bytes(CF_UNICODETEXT, &bytes)?,
                Prepared::Image {
                    dib_bytes,
                    png_bytes,
                    png_format,
                } => {
                    write_global_bytes(CF_DIB, &dib_bytes)?;
                    write_global_bytes(png_format, &png_bytes)?;
                }
                Prepared::Files {
                    drop_bytes,
                    drop_effect_format,
                } => {
                    write_global_bytes(CF_HDROP, &drop_bytes)?;
                    if let Some(effect_fmt) = drop_effect_format {
                        let effect = encode_drop_effect_copy();
                        if let Err(err) = write_global_bytes(effect_fmt, &effect) {
                            eprintln!(
                                "nianlai-platform: failed to write Preferred DropEffect ({err}); CF_HDROP remains set"
                            );
                        }
                    }
                }
            }
        }

        Ok(unsafe { GetClipboardSequenceNumber() })
    }

    fn foreground_window(&self) -> Option<isize> {
        let hwnd = unsafe { GetForegroundWindow() };
        (!hwnd.is_null()).then_some(hwnd as isize)
    }

    fn paste_to_window(&self, target_hwnd: Option<isize>) -> Result<bool> {
        if let Some(hwnd) = target_hwnd {
            // SAFETY: Best-effort focus restoration before sending Ctrl+V.
            unsafe {
                let _ = SetForegroundWindow(hwnd as HWND);
            }
            thread::sleep(PASTE_FOCUS_DELAY);
        }

        let mut inputs = Vec::with_capacity(7);
        for alt_vk in [VK_MENU, VK_LMENU, VK_RMENU] {
            // SAFETY: Queries current key state without mutating system queues.
            if unsafe { GetAsyncKeyState(i32::from(alt_vk)) } < 0 {
                inputs.push(key_input(alt_vk, KEYEVENTF_KEYUP));
            }
        }
        inputs.push(key_input(VK_CONTROL, 0));
        inputs.push(key_input(VK_V, 0));
        inputs.push(key_input(VK_V, KEYEVENTF_KEYUP));
        inputs.push(key_input(VK_CONTROL, KEYEVENTF_KEYUP));

        // SAFETY: `inputs` is a contiguous slice of valid `INPUT` structs.
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        Ok(sent as usize == inputs.len())
    }

    fn start_listener(
        &self,
        on_change: Box<dyn Fn(u32) + Send + Sync>,
    ) -> Result<ClipboardListenerGuard> {
        let (tx, rx) = mpsc::sync_channel::<Result<isize>>(1);
        let handle = thread::Builder::new()
            .name("nianlai-clipboard-listener".into())
            .spawn(move || {
                let class_name = to_wide_null("NianlaiClipboardListenerWindow")
                    .expect("static class name contains no NUL");
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    style: 0,
                    lpfnWndProc: Some(listener_wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: ptr::null_mut(),
                    hIcon: ptr::null_mut(),
                    hCursor: ptr::null_mut(),
                    hbrBackground: ptr::null_mut(),
                    lpszMenuName: ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                    hIconSm: ptr::null_mut(),
                };
                // SAFETY: `wc` is initialized and `class_name` lives through the call.
                let atom = unsafe { RegisterClassExW(&wc) };
                if atom == 0 && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS {
                    let err = unsafe { GetLastError() };
                    let _ = tx.send(Err(NianlaiError::Platform(format!(
                        "RegisterClassExW failed (error {err})"
                    ))));
                    return;
                }

                // SAFETY: Creates a hidden message-only window owned by this thread.
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        ptr::null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null(),
                    )
                };
                if hwnd.is_null() {
                    let err = unsafe { GetLastError() };
                    let _ = tx.send(Err(NianlaiError::Platform(format!(
                        "CreateWindowExW(HWND_MESSAGE) failed (error {err})"
                    ))));
                    return;
                }

                let state_ptr = Box::into_raw(Box::new(ListenerState { on_change }));
                // SAFETY: `state_ptr` remains valid until reclaimed after the message loop exits.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                }

                if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
                    let err = unsafe { GetLastError() };
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(hwnd);
                        drop(Box::from_raw(state_ptr));
                    }
                    let _ = tx.send(Err(NianlaiError::Platform(format!(
                        "AddClipboardFormatListener failed (error {err})"
                    ))));
                    return;
                }

                let _ = tx.send(Ok(hwnd as isize));

                let mut msg = MSG {
                    hwnd: ptr::null_mut(),
                    message: 0,
                    wParam: 0,
                    lParam: 0,
                    time: 0,
                    pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
                };
                // SAFETY: Standard Win32 message loop for the thread-owned message-only window.
                loop {
                    let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
                    if ret <= 0 {
                        break;
                    }
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                // SAFETY: Message loop exited and window is destroyed; no further callbacks can read `state_ptr`.
                unsafe {
                    drop(Box::from_raw(state_ptr));
                }
            })
            .map_err(|err| {
                NianlaiError::Platform(format!("failed to spawn clipboard listener thread: {err}"))
            })?;

        let hwnd_raw = match rx.recv() {
            Ok(Ok(hwnd)) => hwnd,
            Ok(Err(err)) => {
                let _ = handle.join();
                return Err(err);
            }
            Err(_) => {
                let _ = handle.join();
                return Err(NianlaiError::Platform(
                    "clipboard listener thread exited before signaling ready".into(),
                ));
            }
        };

        let mut join_handle = Some(handle);
        Ok(ClipboardListenerGuard::new(move || {
            // SAFETY: Posting `WM_CLOSE` causes the listener thread to remove its listener, destroy HWND, and quit.
            unsafe {
                let _ = PostMessageW(hwnd_raw as HWND, WM_CLOSE, 0, 0);
            }
            if let Some(h) = join_handle.take() {
                let _ = h.join();
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn make_dib_header(width: i32, height: i32, bit_count: u16, compression: u32) -> Vec<u8> {
        let mut h = vec![0u8; BITMAPINFOHEADER_SIZE];
        h[0..4].copy_from_slice(&(BITMAPINFOHEADER_SIZE as u32).to_le_bytes());
        h[4..8].copy_from_slice(&width.to_le_bytes());
        h[8..12].copy_from_slice(&height.to_le_bytes());
        h[12..14].copy_from_slice(&1u16.to_le_bytes());
        h[14..16].copy_from_slice(&bit_count.to_le_bytes());
        h[16..20].copy_from_slice(&compression.to_le_bytes());
        h
    }

    #[test]
    fn sensitive_format_matrix() {
        assert!(!is_sensitive_format_set(&[]));
        assert!(!is_sensitive_format_set(&[
            ("PNG", None),
            ("HTML Format", None)
        ]));
        assert!(is_sensitive_format_set(&[(
            "ExcludeClipboardContentFromMonitorProcessing",
            None
        )]));
        assert!(is_sensitive_format_set(&[(
            "Clipboard Viewer Ignore",
            None
        )]));
        // Case-sensitive matching per Microsoft spec.
        assert!(!is_sensitive_format_set(&[(
            "clipboard viewer ignore",
            None
        )]));
        assert!(is_sensitive_format_set(&[(
            "CanIncludeInClipboardHistory",
            Some(0)
        )]));
        assert!(!is_sensitive_format_set(&[(
            "CanIncludeInClipboardHistory",
            Some(1)
        )]));
        assert!(!is_sensitive_format_set(&[(
            "CanIncludeInClipboardHistory",
            None
        )]));
        // Cloud upload disabled MUST NOT skip local clipboard history.
        assert!(!is_sensitive_format_set(&[(
            "CanUploadToCloudClipboard",
            Some(0)
        )]));
    }

    #[test]
    fn dib_24bit_and_32bit_positive_negative_height_and_oversized_rejection() {
        // 2x2 24-bit bottom-up (row padded from 6 bytes to 8 bytes).
        // Bottom row: red, green; Top row: blue, white.
        let mut dib24 = make_dib_header(2, 2, 24, BI_RGB);
        dib24.extend_from_slice(&[
            0, 0, 255, 0, 255, 0, 0, 0, // bottom row (BGR) + 2-byte padding
            255, 0, 0, 255, 255, 255, 0, 0, // top row (BGR) + 2-byte padding
        ]);
        let (png24, w, h) = parse_dib_to_png(&dib24).unwrap();
        assert_eq!((w, h), (2, 2));
        let img24 = decode_png_checked(&png24).unwrap();
        assert_eq!(img24.get_pixel(0, 0), &Rgba([0, 0, 255, 255]));
        assert_eq!(img24.get_pixel(1, 0), &Rgba([255, 255, 255, 255]));
        assert_eq!(img24.get_pixel(0, 1), &Rgba([255, 0, 0, 255]));
        assert_eq!(img24.get_pixel(1, 1), &Rgba([0, 255, 0, 255]));

        // 2x2 32-bit top-down (negative biHeight), all-zero alpha => opaque.
        let mut dib32_td = make_dib_header(2, -2, 32, BI_RGB);
        dib32_td.extend_from_slice(&[
            10, 20, 30, 0, 40, 50, 60, 0, // top row (BGRA)
            70, 80, 90, 0, 100, 110, 120, 0, // bottom row (BGRA)
        ]);
        let (png32, w, h) = parse_dib_to_png(&dib32_td).unwrap();
        assert_eq!((w, h), (2, 2));
        let img32 = decode_png_checked(&png32).unwrap();
        assert_eq!(img32.get_pixel(0, 0), &Rgba([30, 20, 10, 255]));
        assert_eq!(img32.get_pixel(1, 1), &Rgba([120, 110, 100, 255]));

        // 1x1 32-bit BI_BITFIELDS (BITMAPINFOHEADER + 3 masks).
        let mut dib_bf = make_dib_header(1, 1, 32, BI_BITFIELDS);
        dib_bf.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dib_bf.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dib_bf.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        dib_bf.extend_from_slice(&0x0012_3456u32.to_le_bytes()); // pixel
        let (png_bf, w, h) = parse_dib_to_png(&dib_bf).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(
            decode_png_checked(&png_bf).unwrap().get_pixel(0, 0),
            &Rgba([0x12, 0x34, 0x56, 255])
        );

        // Oversized dimensions rejected cleanly.
        let huge = make_dib_header((MAX_DIM + 1) as i32, 1, 32, BI_RGB);
        assert!(parse_dib_to_png(&huge).is_err());
        let huge_alloc = make_dib_header(8192, 8192, 32, BI_RGB);
        assert!(parse_dib_to_png(&huge_alloc).is_err());
    }

    #[test]
    fn png_to_dib_to_png_round_trip() {
        let mut src = RgbaImage::new(3, 2);
        src.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        src.put_pixel(1, 0, Rgba([0, 255, 0, 128]));
        src.put_pixel(2, 0, Rgba([0, 0, 255, 200]));
        src.put_pixel(0, 1, Rgba([10, 20, 30, 40]));
        src.put_pixel(1, 1, Rgba([100, 150, 200, 255]));
        src.put_pixel(2, 1, Rgba([250, 240, 230, 0]));

        let png = encode_rgba_png(&src).unwrap();
        let dib = encode_png_to_dib_bytes(&png).unwrap();
        let (png_back, w, h) = parse_dib_to_png(&dib).unwrap();
        assert_eq!((w, h), (3, 2));
        let dst = decode_png_checked(&png_back).unwrap();
        assert_eq!(dst.as_raw(), src.as_raw());
    }

    #[test]
    fn dropfiles_encode_parse_unicode_multiple_and_empty() {
        assert!(encode_dropfiles_bytes(&[]).is_err());
        assert!(encode_dropfiles_bytes(&[PathBuf::from("a\0b.txt")]).is_err());

        let paths = vec![
            PathBuf::from(r"C:\测试目录\报告 一.pdf"),
            PathBuf::from(r"D:\Photos\猫耳.png"),
        ];
        let encoded = encode_dropfiles_bytes(&paths).unwrap();
        let decoded = parse_dropfiles_bytes(&encoded).unwrap();
        assert_eq!(decoded, paths);
    }

    #[test]
    fn preferred_drop_effect_copy_encoding_and_format() {
        assert_eq!(FORMAT_PREFERRED_DROP_EFFECT, "Preferred DropEffect");
        assert_eq!(DROPEFFECT_COPY, 1u32);
        assert_eq!(encode_drop_effect_copy(), 1u32.to_le_bytes());
        assert_eq!(
            u32::from_le_bytes(encode_drop_effect_copy()),
            DROPEFFECT_COPY
        );
    }

    #[test]
    fn listener_starts_and_stops_cleanly() {
        let clip = WindowsClipboard;
        let guard = clip.start_listener(Box::new(|_seq| {})).unwrap();
        drop(guard);
    }
}
