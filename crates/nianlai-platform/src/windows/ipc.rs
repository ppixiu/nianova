//! Windows Named Pipe IPC backend with protected SDDL DACLs and overlapped I/O timeouts.

use std::ffi::{OsString, c_void};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use nianlai_ext_sdk::{NianlaiError, Result};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
    ERROR_SEM_TIMEOUT, GetLastError, HANDLE, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_READ_EA, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, READ_CONTROL, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, SYNCHRONIZE, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::core::PWSTR;

use crate::ipc::{DEFAULT_IPC_IO_TIMEOUT, build_pipe_sddl, validate_sid_string};
use crate::windows::{OwnedHandle, to_wide_null};

const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
const PIPE_DEFAULT_TIMEOUT_MS: u32 = 5_000;
const MAX_PIPE_INSTANCES: u32 = 16;

/// Explicit Named Pipe client access mask matching `PIPE_CLIENT_SDDL_MASK` (`0x0012019B`).
/// Omits `FILE_CREATE_PIPE_INSTANCE` (`0x0004`).
const PIPE_CLIENT_ACCESS_MASK: u32 = FILE_READ_DATA
    | FILE_WRITE_DATA
    | FILE_READ_EA
    | FILE_WRITE_EA
    | FILE_READ_ATTRIBUTES
    | FILE_WRITE_ATTRIBUTES
    | READ_CONTROL
    | SYNCHRONIZE;

struct LocalFreeGuard(*mut c_void);

impl Drop for LocalFreeGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer was allocated by Windows APIs documented to require `LocalFree`.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

fn pipe_path(pipe_name: &str) -> String {
    format!(r"\\.\pipe\{pipe_name}")
}

fn timeout_to_wait_ms(timeout: Option<Duration>) -> u32 {
    match timeout {
        None => INFINITE,
        // Clamp below `INFINITE` (`u32::MAX`) so a huge finite duration never turns infinite.
        Some(dur) => dur.as_millis().min(u128::from(INFINITE - 1)) as u32,
    }
}

fn create_manual_event() -> io::Result<OwnedHandle> {
    // SAFETY: creates an unnamed manual-reset initially non-signaled event handle.
    let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    OwnedHandle::from_raw(raw)
        .ok_or_else(|| io::Error::from_raw_os_error(unsafe { GetLastError() } as i32))
}

fn finish_cancelled_overlapped(
    handle: &OwnedHandle,
    overlapped: &OVERLAPPED,
    wait_result: u32,
    wait_err: u32,
    is_read: bool,
) -> io::Result<usize> {
    // SAFETY: `overlapped` is still pinned on the caller's stack for the pending operation on `handle`.
    unsafe {
        CancelIoEx(handle.raw(), overlapped);
    }
    let mut transferred: u32 = 0;
    // SAFETY: passing `bWait = 1` guarantees the kernel finishes touching `overlapped` and the
    // caller's I/O buffer before this function returns.
    let res = unsafe { GetOverlappedResult(handle.raw(), overlapped, &mut transferred, 1) };
    if res != 0 {
        return Ok(transferred as usize);
    }
    let final_err = unsafe { GetLastError() };
    if final_err == ERROR_OPERATION_ABORTED {
        if wait_result == WAIT_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe I/O timed out",
            ));
        }
        return Err(io::Error::from_raw_os_error(wait_err as i32));
    }
    if is_read && (final_err == ERROR_BROKEN_PIPE || final_err == ERROR_PIPE_NOT_CONNECTED) {
        return Ok(0);
    }
    Err(io::Error::from_raw_os_error(final_err as i32))
}

fn connect_named_pipe_overlapped(handle: &OwnedHandle) -> Result<()> {
    let event = create_manual_event()?;
    let overlapped = OVERLAPPED {
        hEvent: event.raw(),
        ..OVERLAPPED::default()
    };
    // SAFETY: `handle` is an exclusively owned overlapped pipe instance; `overlapped` and `event`
    // stay alive until completion or synchronous cancellation via `GetOverlappedResult(..., 1)`.
    let ok =
        unsafe { ConnectNamedPipe(handle.raw(), (&overlapped as *const OVERLAPPED).cast_mut()) };
    if ok != 0 {
        return Ok(());
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_PIPE_CONNECTED {
        return Ok(());
    }
    if err != ERROR_IO_PENDING {
        return Err(NianlaiError::Io(io::Error::from_raw_os_error(err as i32)));
    }

    // SAFETY: `event` is a valid manual-reset event tied to the pending `ConnectNamedPipe`.
    let wait = unsafe { WaitForSingleObject(event.raw(), INFINITE) };
    if wait != WAIT_OBJECT_0 {
        let wait_err = unsafe { GetLastError() };
        unsafe {
            CancelIoEx(handle.raw(), &overlapped);
        }
        let mut dummy: u32 = 0;
        let res = unsafe { GetOverlappedResult(handle.raw(), &overlapped, &mut dummy, 1) };
        if res != 0 {
            return Ok(());
        }
        let final_err = unsafe { GetLastError() };
        if final_err == ERROR_PIPE_CONNECTED {
            return Ok(());
        }
        let code = if final_err == ERROR_OPERATION_ABORTED {
            wait_err
        } else {
            final_err
        };
        return Err(NianlaiError::Io(io::Error::from_raw_os_error(code as i32)));
    }

    let mut dummy: u32 = 0;
    // SAFETY: event signaled completion; `bWait = 1` confirms finalization before `overlapped` drops.
    let res = unsafe { GetOverlappedResult(handle.raw(), &overlapped, &mut dummy, 1) };
    if res == 0 {
        let final_err = unsafe { GetLastError() };
        if final_err == ERROR_PIPE_CONNECTED {
            return Ok(());
        }
        return Err(NianlaiError::Io(io::Error::from_raw_os_error(
            final_err as i32,
        )));
    }
    Ok(())
}

/// Returns the current process token user's SID formatted as `S-1-...`.
pub fn current_user_sid_string() -> Result<String> {
    let mut token_raw: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle valid for the current process.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(NianlaiError::Io(io::Error::from_raw_os_error(err as i32)));
    }
    let token = OwnedHandle::from_raw(token_raw).ok_or_else(|| {
        NianlaiError::Platform("OpenProcessToken succeeded with null handle".into())
    })?;

    let mut needed: u32 = 0;
    // SAFETY: querying required buffer size with null output pointer and zero length.
    let _ = unsafe { GetTokenInformation(token.raw(), TokenUser, ptr::null_mut(), 0, &mut needed) };
    let size_err = unsafe { GetLastError() };
    if size_err != ERROR_INSUFFICIENT_BUFFER || needed < size_of::<TOKEN_USER>() as u32 {
        return Err(NianlaiError::Io(io::Error::from_raw_os_error(
            size_err as i32,
        )));
    }

    // Allocate u64 words so the buffer satisfies TOKEN_USER pointer alignment.
    let words = (needed as usize).div_ceil(size_of::<u64>());
    let mut buf = vec![0u64; words];
    let buf_len_usize = buf
        .len()
        .checked_mul(size_of::<u64>())
        .ok_or_else(|| NianlaiError::Platform("TokenUser buffer size overflow".into()))?;
    let buf_bytes = u32::try_from(buf_len_usize)
        .map_err(|_| NianlaiError::Platform("TokenUser buffer size exceeds u32::MAX".into()))?;
    // SAFETY: `buf` is 8-byte aligned and at least `needed` bytes long.
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            buf_bytes,
            &mut needed,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(NianlaiError::Io(io::Error::from_raw_os_error(err as i32)));
    }

    // SAFETY: `GetTokenInformation(..., TokenUser, ...)` initialized a valid `TOKEN_USER` at byte 0.
    let sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    if sid.is_null() {
        return Err(NianlaiError::Platform(
            "TokenUser returned a null SID pointer".into(),
        ));
    }

    let mut sid_str_ptr: PWSTR = ptr::null_mut();
    // SAFETY: `sid` points into `buf` which remains alive across this call.
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut sid_str_ptr) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(NianlaiError::Io(io::Error::from_raw_os_error(err as i32)));
    }
    let _guard = LocalFreeGuard(sid_str_ptr.cast());
    if sid_str_ptr.is_null() {
        return Err(NianlaiError::Platform(
            "ConvertSidToStringSidW returned a null string".into(),
        ));
    }

    let mut len = 0usize;
    // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 string.
    let sid_string = unsafe {
        while *sid_str_ptr.add(len) != 0 {
            len += 1;
        }
        let wide = slice::from_raw_parts(sid_str_ptr, len);
        OsString::from_wide(wide).to_string_lossy().into_owned()
    };
    validate_sid_string(&sid_string)?;
    Ok(sid_string)
}

struct RecyclePool {
    next_instance: Mutex<Option<OwnedHandle>>,
    ready: Condvar,
    recycle_mode: AtomicBool,
}

impl RecyclePool {
    fn new() -> Self {
        Self {
            next_instance: Mutex::new(None),
            ready: Condvar::new(),
            recycle_mode: AtomicBool::new(false),
        }
    }
}

/// Windows Named Pipe client/server stream using `FILE_FLAG_OVERLAPPED` for bounded I/O timeouts.
pub struct WindowsIpcStream {
    handle: Option<OwnedHandle>,
    io_timeout: Mutex<Option<Duration>>,
    recycle_pool: Option<Arc<RecyclePool>>,
}

impl WindowsIpcStream {
    fn new(handle: OwnedHandle, recycle_pool: Option<Arc<RecyclePool>>) -> Self {
        Self {
            handle: Some(handle),
            io_timeout: Mutex::new(Some(DEFAULT_IPC_IO_TIMEOUT)),
            recycle_pool,
        }
    }

    fn handle(&self) -> &OwnedHandle {
        self.handle
            .as_ref()
            .expect("WindowsIpcStream handle is present until Drop")
    }

    /// Connects to `\\.\pipe\{pipe_name}` using `PIPE_CLIENT_ACCESS_MASK`,
    /// `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`, and `FILE_FLAG_OVERLAPPED`.
    pub fn connect(pipe_name: &str, timeout_ms: u32) -> Result<Self> {
        let path = pipe_path(pipe_name);
        let wide_path = to_wide_null(&path)?;
        let deadline = if timeout_ms == u32::MAX {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(timeout_ms)))
        };

        loop {
            // SAFETY: `wide_path` is NUL-terminated UTF-16; all other arguments are valid Win32 constants.
            let raw = unsafe {
                CreateFileW(
                    wide_path.as_ptr(),
                    PIPE_CLIENT_ACCESS_MASK,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION | FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                )
            };
            if let Some(handle) = OwnedHandle::from_raw(raw) {
                return Ok(Self::new(handle, None));
            }

            let err = unsafe { GetLastError() };
            if err != ERROR_PIPE_BUSY {
                return Err(NianlaiError::Io(io::Error::from_raw_os_error(err as i32)));
            }

            let wait_ms = match deadline {
                None => INFINITE,
                Some(dl) => {
                    let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                        return Err(NianlaiError::Io(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "timed out waiting for busy pipe {path} (win32 error {ERROR_PIPE_BUSY})"
                            ),
                        )));
                    };
                    let ms = rem.as_millis().min(u128::from(INFINITE - 1)) as u32;
                    if ms == 0 {
                        return Err(NianlaiError::Io(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "timed out waiting for busy pipe {path} (win32 error {ERROR_PIPE_BUSY})"
                            ),
                        )));
                    }
                    ms
                }
            };

            // SAFETY: `wide_path` is NUL-terminated UTF-16.
            let waited = unsafe { WaitNamedPipeW(wide_path.as_ptr(), wait_ms) };
            if waited == 0 {
                let wait_err = unsafe { GetLastError() };
                if wait_err == ERROR_SEM_TIMEOUT {
                    return Err(NianlaiError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("WaitNamedPipeW timed out for {path} (win32 error {wait_err})"),
                    )));
                }
                return Err(NianlaiError::Io(io::Error::from_raw_os_error(
                    wait_err as i32,
                )));
            }
        }
    }

    pub fn set_io_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        *self.io_timeout.lock().unwrap_or_else(|e| e.into_inner()) = timeout;
        Ok(())
    }

    fn current_timeout(&self) -> Option<Duration> {
        *self.io_timeout.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for WindowsIpcStream {
    fn drop(&mut self) {
        let (Some(pool), Some(handle)) = (self.recycle_pool.take(), self.handle.take()) else {
            return;
        };
        // SAFETY: `handle` is exclusively owned by this stream; disconnecting resets it so the
        // pipe object never drops to zero instances in non-elevated recycle mode.
        unsafe {
            DisconnectNamedPipe(handle.raw());
        }
        let mut guard = pool.next_instance.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(handle);
            pool.ready.notify_one();
        }
    }
}

impl Read for WindowsIpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_read = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let event = create_manual_event()?;
        let overlapped = OVERLAPPED {
            hEvent: event.raw(),
            ..OVERLAPPED::default()
        };
        let wait_ms = timeout_to_wait_ms(self.current_timeout());
        let raw_handle = self.handle().raw();

        // SAFETY: `self.handle()` is a valid overlapped pipe handle, `buf` is writable for `to_read`
        // bytes, and `overlapped` remains alive until completion or synchronous cancellation.
        let ok = unsafe {
            ReadFile(
                raw_handle,
                buf.as_mut_ptr(),
                to_read,
                ptr::null_mut(),
                (&overlapped as *const OVERLAPPED).cast_mut(),
            )
        };
        if ok != 0 {
            let mut read: u32 = 0;
            // SAFETY: operation already completed synchronously; retrieve byte count.
            let res = unsafe { GetOverlappedResult(raw_handle, &overlapped, &mut read, 0) };
            if res == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
                    return Ok(0);
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            return Ok(read as usize);
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
            return Ok(0);
        }
        if err != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(err as i32));
        }

        // SAFETY: `event` is a valid manual-reset event tied to the pending `ReadFile`.
        let wait = unsafe { WaitForSingleObject(event.raw(), wait_ms) };
        if wait != WAIT_OBJECT_0 {
            let wait_err = unsafe { GetLastError() };
            return finish_cancelled_overlapped(self.handle(), &overlapped, wait, wait_err, true);
        }

        let mut read: u32 = 0;
        // SAFETY: event signaled completion; `bWait = 1` ensures kernel release of `overlapped`/`buf`.
        let res = unsafe { GetOverlappedResult(raw_handle, &overlapped, &mut read, 1) };
        if res == 0 {
            let final_err = unsafe { GetLastError() };
            if final_err == ERROR_BROKEN_PIPE || final_err == ERROR_PIPE_NOT_CONNECTED {
                return Ok(0);
            }
            return Err(io::Error::from_raw_os_error(final_err as i32));
        }
        Ok(read as usize)
    }
}

impl Write for WindowsIpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let wait_ms = timeout_to_wait_ms(self.current_timeout());
        let raw_handle = self.handle().raw();
        let mut written_total = 0usize;
        while written_total < buf.len() {
            let remaining = &buf[written_total..];
            let chunk = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
            let event = create_manual_event()?;
            let overlapped = OVERLAPPED {
                hEvent: event.raw(),
                ..OVERLAPPED::default()
            };

            // SAFETY: `self.handle()` is a valid overlapped pipe handle, `remaining` is readable for
            // `chunk` bytes, and `overlapped` remains alive until completion or cancellation.
            let ok = unsafe {
                WriteFile(
                    raw_handle,
                    remaining.as_ptr(),
                    chunk,
                    ptr::null_mut(),
                    (&overlapped as *const OVERLAPPED).cast_mut(),
                )
            };
            let written = if ok != 0 {
                let mut count: u32 = 0;
                // SAFETY: operation already completed synchronously; retrieve byte count.
                let res = unsafe { GetOverlappedResult(raw_handle, &overlapped, &mut count, 0) };
                if res == 0 {
                    let err = unsafe { GetLastError() };
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
                count as usize
            } else {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
                // SAFETY: `event` is a valid manual-reset event tied to the pending `WriteFile`.
                let wait = unsafe { WaitForSingleObject(event.raw(), wait_ms) };
                if wait != WAIT_OBJECT_0 {
                    let wait_err = unsafe { GetLastError() };
                    finish_cancelled_overlapped(self.handle(), &overlapped, wait, wait_err, false)?
                } else {
                    let mut count: u32 = 0;
                    // SAFETY: event signaled completion; `bWait = 1` confirms finalization.
                    let res =
                        unsafe { GetOverlappedResult(raw_handle, &overlapped, &mut count, 1) };
                    if res == 0 {
                        let final_err = unsafe { GetLastError() };
                        return Err(io::Error::from_raw_os_error(final_err as i32));
                    }
                    count as usize
                }
            };

            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "WriteFile wrote 0 bytes to named pipe",
                ));
            }
            written_total += written;
        }
        Ok(written_total)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Intentionally avoid `FlushFileBuffers` because it blocks until the remote peer reads all bytes.
        Ok(())
    }
}

/// Windows Named Pipe server listener enforcing `FILE_FLAG_FIRST_PIPE_INSTANCE`,
/// `FILE_FLAG_OVERLAPPED`, `PIPE_REJECT_REMOTE_CLIENTS`, a capped instance limit, and a protected
/// SDDL DACL on every instance.
///
/// Elevated `SYSTEM`/`Administrators` servers hold `GA` and pre-create up to `MAX_PIPE_INSTANCES`
/// independent instances so the pipe never drops to zero instances. If the server itself runs as
/// the restricted client SID (lacking `FILE_CREATE_PIPE_INSTANCE` under `0x0012019B`), Windows
/// rejects additional `CreateNamedPipeW` calls with `ERROR_ACCESS_DENIED`; in that case the
/// listener automatically recycles the single instance handle via `DisconnectNamedPipe` on stream
/// drop so the pipe object stays alive without weakening the DACL.
pub struct WindowsIpcListener {
    pipe_name: String,
    pipe_path_wide: Vec<u16>,
    sddl_wide: Vec<u16>,
    pool: Arc<RecyclePool>,
}

impl WindowsIpcListener {
    /// Binds the first instance of `\\.\pipe\{pipe_name}` with a protected DACL allowing only
    /// `SYSTEM`, `Administrators`, and `allowed_sid` (or the current user SID when `None`).
    pub fn bind(pipe_name: &str, allowed_sid: Option<&str>) -> Result<Self> {
        let sid = match allowed_sid {
            Some(s) => s.to_string(),
            None => current_user_sid_string()?,
        };
        let sddl = build_pipe_sddl(&sid)?;
        let sddl_wide = to_wide_null(&sddl)?;
        let pipe_path_wide = to_wide_null(&pipe_path(pipe_name))?;

        let listener = Self {
            pipe_name: pipe_name.to_string(),
            pipe_path_wide,
            sddl_wide,
            pool: Arc::new(RecyclePool::new()),
        };
        let first = listener.create_pipe_instance(true)?;
        *listener
            .pool
            .next_instance
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(first);
        Ok(listener)
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn accept(&self) -> Result<WindowsIpcStream> {
        let handle = self.take_or_create_instance()?;

        let connect_res = connect_named_pipe_overlapped(&handle);
        // Replenish the next listening instance BEFORE returning an accepted stream or dropping
        // a failed handle so the pipe object never drops to zero instances while alive.
        let recycle_pool = self.replenish_or_mark_recycle();
        let stream = WindowsIpcStream::new(handle, recycle_pool);

        connect_res?;
        Ok(stream)
    }

    fn take_or_create_instance(&self) -> Result<OwnedHandle> {
        let mut guard = self
            .pool
            .next_instance
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(h) = guard.take() {
                return Ok(h);
            }
            if !self.pool.recycle_mode.load(Ordering::Acquire) {
                drop(guard);
                return self.create_pipe_instance(false);
            }
            guard = self
                .pool
                .ready
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn replenish_or_mark_recycle(&self) -> Option<Arc<RecyclePool>> {
        let mut guard = self
            .pool
            .next_instance
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return None;
        }
        match self.create_pipe_instance(false) {
            Ok(next) => {
                *guard = Some(next);
                None
            }
            Err(NianlaiError::Io(ref err))
                if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) =>
            {
                self.pool.recycle_mode.store(true, Ordering::Release);
                Some(Arc::clone(&self.pool))
            }
            Err(_) => None,
        }
    }

    fn create_pipe_instance(&self, is_first: bool) -> Result<OwnedHandle> {
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `self.sddl_wide` is NUL-terminated UTF-16; returned descriptor is freed by `LocalFreeGuard`.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                self.sddl_wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(NianlaiError::Platform(format!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed with error {err}"
            )));
        }
        let _sd_guard = LocalFreeGuard(sd);

        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };

        let open_mode = if is_first {
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED
        };
        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

        // SAFETY: `self.pipe_path_wide` is NUL-terminated UTF-16 and `sa` points to a valid security descriptor
        // that stays alive for the duration of `CreateNamedPipeW`.
        let raw = unsafe {
            CreateNamedPipeW(
                self.pipe_path_wide.as_ptr(),
                open_mode,
                pipe_mode,
                MAX_PIPE_INSTANCES,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                PIPE_DEFAULT_TIMEOUT_MS,
                &sa,
            )
        };
        OwnedHandle::from_raw(raw).ok_or_else(|| {
            let err = unsafe { GetLastError() };
            NianlaiError::Io(io::Error::from_raw_os_error(err as i32))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows_sys::Win32::Storage::FileSystem::FILE_CREATE_PIPE_INSTANCE;

    use super::*;
    use crate::ipc::{PlatformIpcListener, PlatformIpcStream};

    fn unique_pipe_name(tag: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("nianlai-test-{tag}-{}-{nanos}", std::process::id())
    }

    #[test]
    fn client_access_mask_matches_sddl_and_excludes_create_instance() {
        assert_eq!(PIPE_CLIENT_ACCESS_MASK, 0x0012_019B);
        assert_eq!(PIPE_CLIENT_ACCESS_MASK & FILE_CREATE_PIPE_INSTANCE, 0);
    }

    #[test]
    fn current_user_sid_is_valid() {
        let sid = current_user_sid_string().unwrap();
        assert!(validate_sid_string(&sid).is_ok(), "unexpected SID: {sid:?}");
    }

    #[test]
    fn loopback_pipe_enforces_first_instance_transfers_bytes_eof_reconnect_timeout_and_unblocks() {
        let pipe_name = unique_pipe_name("loopback");
        let listener = Arc::new(PlatformIpcListener::bind(&pipe_name, None).unwrap());
        assert_eq!(listener.pipe_name(), pipe_name);

        // Duplicate bind on the same pipe name must fail because of FILE_FLAG_FIRST_PIPE_INSTANCE.
        let dup = PlatformIpcListener::bind(&pipe_name, None);
        assert!(dup.is_err(), "duplicate bind unexpectedly succeeded");

        let stopping = Arc::new(AtomicBool::new(false));
        let server_listener = Arc::clone(&listener);
        let server_stopping = Arc::clone(&stopping);
        let server = thread::spawn(move || {
            let mut stream = server_listener.accept().unwrap();
            assert!(!server_stopping.load(Ordering::SeqCst));

            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"ping-nianlai");

            stream.write_all(b"pong-nianlai").unwrap();
            stream.flush().unwrap();

            // Client drop must yield clean EOF (Ok(0)).
            let eof = stream.read(&mut buf).unwrap();
            assert_eq!(eof, 0);
            drop(stream);

            // Second connection succeeds back-to-back without dropping the pipe to zero instances.
            let mut stream2 = server_listener.accept().unwrap();
            stream2
                .set_io_timeout(Some(Duration::from_millis(80)))
                .unwrap();
            let timeout_err = stream2.read(&mut buf).unwrap_err();
            assert_eq!(timeout_err.kind(), io::ErrorKind::TimedOut);
            stream2
                .set_io_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream2.write_all(b"after-timeout").unwrap();
            // Wait for client EOF before dropping so recycled single-instance mode never discards
            // buffered outbound bytes via DisconnectNamedPipe before the client reads them.
            assert_eq!(stream2.read(&mut buf).unwrap(), 0);
            drop(stream2);

            // Third accept is unblocked by a dummy connect after setting `stopping`.
            let _wake = server_listener.accept().unwrap();
            assert!(server_stopping.load(Ordering::SeqCst));
        });

        let mut client = PlatformIpcStream::connect(&pipe_name, 2_000).unwrap();
        client.write_all(b"ping-nianlai").unwrap();
        client.flush().unwrap();

        let mut reply = [0u8; 64];
        let n = client.read(&mut reply).unwrap();
        assert_eq!(&reply[..n], b"pong-nianlai");
        drop(client);

        // Immediately reconnect while the server handles EOF and drops the first stream.
        let mut client2 = PlatformIpcStream::connect(&pipe_name, 2_000).unwrap();
        let n2 = client2.read(&mut reply).unwrap();
        assert_eq!(&reply[..n2], b"after-timeout");
        drop(client2);

        thread::sleep(Duration::from_millis(25));
        stopping.store(true, Ordering::SeqCst);
        let dummy = PlatformIpcStream::connect(&pipe_name, 2_000).unwrap();
        drop(dummy);

        server.join().unwrap();
    }
}
