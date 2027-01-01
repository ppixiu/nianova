//! Windows NTFS USN Change Journal and MFT enumeration backend.

use std::ffi::OsString;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_IO_PENDING, ERROR_JOURNAL_DELETE_IN_PROGRESS,
    ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE, ERROR_OPERATION_ABORTED, GENERIC_READ,
    GENERIC_WRITE, GetLastError, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetVolumeInformationW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};
use windows_sys::Win32::System::Ioctl::{
    CREATE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL, FSCTL_ENUM_USN_DATA,
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0, READ_USN_JOURNAL_DATA_V0,
    USN_JOURNAL_DATA_V0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::usn::{
    UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnUnavailableReason,
    append_usn_buffer_to_snapshot, parse_usn_records, usn_record_to_event,
};
use crate::windows::{OwnedHandle, to_wide_null};

const USN_BUFFER_U64_LEN: usize = (64 * 1024) / size_of::<u64>();
const USN_ENUM_BUFFER_U64_LEN: usize = (256 * 1024) / size_of::<u64>();
const USN_ENUM_POLL_INTERVAL_MS: u32 = 50;

/// Normalizes a volume root like `"D:\\"`, `"d:/"`, or `"d:"` to `("D:\\", r"\\.\D:")`.
fn normalize_volume_root(volume_root: &str) -> Result<(String, String), UsnUnavailableReason> {
    let trimmed = volume_root.trim();
    let bytes = trimmed.as_bytes();
    let valid_letter = bytes.first().is_some_and(|b| b.is_ascii_alphabetic());
    let valid_suffix = matches!(bytes, [_, b':'] | [_, b':', b'\\' | b'/']);
    if !valid_letter || !valid_suffix {
        return Err(UsnUnavailableReason::Io(format!(
            "invalid Windows volume root: {volume_root:?}"
        )));
    }
    let drive = (bytes[0] as char).to_ascii_uppercase();
    Ok((format!("{drive}:\\"), format!(r"\\.\{drive}:")))
}

fn map_win32_error(err: u32, context: &str) -> UsnUnavailableReason {
    match err {
        ERROR_ACCESS_DENIED => UsnUnavailableReason::AccessDenied,
        ERROR_JOURNAL_NOT_ACTIVE => UsnUnavailableReason::JournalNotActive,
        ERROR_JOURNAL_DELETE_IN_PROGRESS => UsnUnavailableReason::JournalDeleting,
        ERROR_JOURNAL_ENTRY_DELETED => UsnUnavailableReason::JournalEntryDeleted,
        other => UsnUnavailableReason::Io(format!(
            "{context}: {}",
            io::Error::from_raw_os_error(other as i32)
        )),
    }
}

fn ensure_ntfs_volume(root_path: &str) -> Result<(), UsnUnavailableReason> {
    let root_wide = to_wide_null(root_path).map_err(|e| UsnUnavailableReason::Io(e.to_string()))?;
    let mut fs_name_buf = [0u16; 32];
    // SAFETY: `root_wide` is NUL-terminated UTF-16 and `fs_name_buf` holds 32 UTF-16 code units.
    let ok = unsafe {
        GetVolumeInformationW(
            root_wide.as_ptr(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            fs_name_buf.as_mut_ptr(),
            fs_name_buf.len() as u32,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, "GetVolumeInformationW"));
    }
    let len = fs_name_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name_buf.len());
    let fs_name = OsString::from_wide(&fs_name_buf[..len])
        .to_string_lossy()
        .into_owned();
    if !fs_name.eq_ignore_ascii_case("NTFS") {
        return Err(UsnUnavailableReason::NotNtfs);
    }
    Ok(())
}

fn open_volume_device(device_path: &str) -> Result<OwnedHandle, UsnUnavailableReason> {
    open_volume_device_with_access(device_path, GENERIC_READ)
}

fn open_volume_device_with_access(
    device_path: &str,
    desired_access: u32,
) -> Result<OwnedHandle, UsnUnavailableReason> {
    let wide = to_wide_null(device_path).map_err(|e| UsnUnavailableReason::Io(e.to_string()))?;
    // SAFETY: `wide` is NUL-terminated UTF-16; shares read/write/delete for live volumes.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    OwnedHandle::from_raw(raw).ok_or_else(|| {
        let err = unsafe { GetLastError() };
        map_win32_error(err, "CreateFileW")
    })
}

/// Ensures an NTFS USN journal exists on `volume_root`, creating it if missing.
///
/// Requires an elevated process with permission to open the volume for `GENERIC_WRITE`.
pub fn ensure_ntfs_usn_journal(volume_root: &str) -> Result<(), UsnUnavailableReason> {
    let (root_path, device_path) = normalize_volume_root(volume_root)?;
    ensure_ntfs_volume(&root_path)?;
    let volume = open_volume_device_with_access(&device_path, GENERIC_READ | GENERIC_WRITE)?;
    let create_data = CREATE_USN_JOURNAL_DATA {
        MaximumSize: 32 * 1024 * 1024,
        AllocationDelta: 4 * 1024 * 1024,
    };
    let mut bytes_returned: u32 = 0;
    // SAFETY: `volume` is a valid read/write volume handle and `create_data` is initialized.
    let ok = unsafe {
        DeviceIoControl(
            volume.raw(),
            FSCTL_CREATE_USN_JOURNAL,
            (&create_data as *const CREATE_USN_JOURNAL_DATA).cast(),
            size_of::<CREATE_USN_JOURNAL_DATA>() as u32,
            ptr::null_mut(),
            0,
            &mut bytes_returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, "FSCTL_CREATE_USN_JOURNAL"));
    }
    Ok(())
}

fn open_volume_device_overlapped(device_path: &str) -> Result<OwnedHandle, UsnUnavailableReason> {
    let wide = to_wide_null(device_path).map_err(|e| UsnUnavailableReason::Io(e.to_string()))?;
    // SAFETY: `wide` is NUL-terminated UTF-16; `FILE_FLAG_OVERLAPPED` enables async IOCTLs on the
    // persistent volume handle and share flags allow concurrent volume access.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    OwnedHandle::from_raw(raw).ok_or_else(|| {
        let err = unsafe { GetLastError() };
        map_win32_error(err, "CreateFileW(overlapped)")
    })
}

fn create_manual_reset_event() -> io::Result<OwnedHandle> {
    // SAFETY: default security attributes, manual-reset = TRUE, initial state = non-signaled.
    let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    OwnedHandle::from_raw(raw).ok_or_else(io::Error::last_os_error)
}

fn timeout_to_millis(timeout: Option<Duration>) -> u32 {
    match timeout {
        None => INFINITE,
        Some(d) => {
            let ms = d.as_millis();
            if ms == 0 && !d.is_zero() {
                1
            } else {
                ms.min(u128::from(INFINITE - 1)) as u32
            }
        }
    }
}

fn query_usn_journal_overlapped(
    volume: &OwnedHandle,
    event: HANDLE,
) -> Result<USN_JOURNAL_DATA_V0, UsnUnavailableReason> {
    // SAFETY: `event` is a valid manual-reset event handle owned by the caller.
    unsafe {
        ResetEvent(event);
    }
    let mut journal = USN_JOURNAL_DATA_V0::default();
    let mut bytes_returned: u32 = 0;
    let mut overlapped = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    // SAFETY: `volume` is a valid `FILE_FLAG_OVERLAPPED` volume handle, `journal` is properly
    // sized/aligned, and `overlapped` stays on the stack until `GetOverlappedResult` completes.
    let ok = unsafe {
        DeviceIoControl(
            volume.raw(),
            FSCTL_QUERY_USN_JOURNAL,
            ptr::null(),
            0,
            (&mut journal as *mut USN_JOURNAL_DATA_V0).cast(),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut bytes_returned,
            &mut overlapped,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(map_win32_error(err, "FSCTL_QUERY_USN_JOURNAL"));
        }
        // SAFETY: `overlapped` belongs to the pending query above; `bWait = TRUE` blocks until the
        // kernel releases the stack `overlapped` and `journal` buffers.
        let got = unsafe { GetOverlappedResult(volume.raw(), &overlapped, &mut bytes_returned, 1) };
        if got == 0 {
            let oerr = unsafe { GetLastError() };
            return Err(map_win32_error(oerr, "FSCTL_QUERY_USN_JOURNAL overlapped"));
        }
    }
    if (bytes_returned as usize) < size_of::<USN_JOURNAL_DATA_V0>() {
        return Err(UsnUnavailableReason::Io(format!(
            "FSCTL_QUERY_USN_JOURNAL returned short buffer: {bytes_returned} bytes"
        )));
    }
    Ok(journal)
}

/// Manual-reset Windows event used to wake a worker blocked in [`UsnVolumeReader`].
///
/// Safe to share across threads for concurrent `signal`, `reset`, and `wait` calls.
pub struct UsnWakeEvent {
    handle: OwnedHandle,
}

// SAFETY: `UsnWakeEvent` wraps a Win32 event handle; `SetEvent`, `ResetEvent`, and
// `WaitForSingleObject` are thread-safe kernel operations and the handle stays open for
// the lifetime of `UsnWakeEvent`.
unsafe impl Sync for UsnWakeEvent {}

impl UsnWakeEvent {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            handle: create_manual_reset_event()?,
        })
    }

    pub fn signal(&self) {
        // SAFETY: `self.handle` holds a live Win32 event handle.
        unsafe {
            SetEvent(self.handle.raw());
        }
    }

    pub fn reset(&self) {
        // SAFETY: `self.handle` holds a live Win32 event handle.
        unsafe {
            ResetEvent(self.handle.raw());
        }
    }

    /// Waits up to `timeout` (`None` = indefinitely). Returns `true` when signaled, `false` on timeout.
    pub fn wait(&self, timeout: Option<Duration>) -> bool {
        // SAFETY: `self.handle` holds a live Win32 event handle.
        let res = unsafe { WaitForSingleObject(self.handle.raw(), timeout_to_millis(timeout)) };
        res == WAIT_OBJECT_0
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.handle.raw()
    }
}

/// Outcome of a blocking [`UsnVolumeReader::wait_and_read_changes`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsnWaitOutcome {
    Changes(UsnJournalCursor, Vec<UsnRecordEvent>),
    Woken,
    TimedOut,
}

/// Persistent overlapped NTFS volume handle with a reusable 64 KiB USN read buffer.
pub struct UsnVolumeReader {
    volume_root: String,
    volume: OwnedHandle,
    io_event: OwnedHandle,
    buf: Vec<u64>,
}

impl UsnVolumeReader {
    pub fn open(volume_root: &str) -> Result<Self, UsnUnavailableReason> {
        let (root_path, device_path) = normalize_volume_root(volume_root)?;
        ensure_ntfs_volume(&root_path)?;
        let volume = open_volume_device_overlapped(&device_path)?;
        let io_event = create_manual_reset_event()
            .map_err(|e| UsnUnavailableReason::Io(format!("CreateEventW(io_event): {e}")))?;
        query_usn_journal_overlapped(&volume, io_event.raw())?;
        Ok(Self {
            volume_root: root_path,
            volume,
            io_event,
            buf: vec![0u64; USN_BUFFER_U64_LEN],
        })
    }

    pub fn volume_root(&self) -> &str {
        &self.volume_root
    }

    /// Blocks in the kernel until USN records arrive, `wake_event` fires, or `timeout` elapses.
    ///
    /// On return, any in-flight overlapped I/O has either completed or been cancelled via
    /// `CancelIoEx` and drained with `GetOverlappedResult(..., TRUE)`, so stack `OVERLAPPED` and
    /// `self.buf` are never referenced by the kernel after this function returns.
    pub fn wait_and_read_changes(
        &mut self,
        cursor: &UsnJournalCursor,
        reason_mask: u32,
        wake_event: &UsnWakeEvent,
        timeout: Option<Duration>,
    ) -> Result<UsnWaitOutcome, UsnUnavailableReason> {
        // SAFETY: `wake_event.raw()` is a valid event handle; 0 ms timeout performs a non-blocking poll.
        if unsafe { WaitForSingleObject(wake_event.raw(), 0) } == WAIT_OBJECT_0 {
            return Ok(UsnWaitOutcome::Woken);
        }

        // SAFETY: `self.io_event` is a valid manual-reset event handle owned by `self`.
        unsafe {
            ResetEvent(self.io_event.raw());
        }

        let read_data = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: cursor.next_usn,
            ReasonMask: reason_mask,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 1,
            UsnJournalID: cursor.journal_id,
        };
        let out_len = (self.buf.len() * size_of::<u64>()) as u32;
        let mut overlapped = OVERLAPPED {
            hEvent: self.io_event.raw(),
            ..Default::default()
        };
        let mut bytes_returned: u32 = 0;

        // SAFETY: `read_data`, `overlapped`, and `self.buf` remain alive and pinned for the entire
        // pending I/O lifetime, which is fully drained before this function returns.
        let ok = unsafe {
            DeviceIoControl(
                self.volume.raw(),
                FSCTL_READ_USN_JOURNAL,
                (&read_data as *const READ_USN_JOURNAL_DATA_V0).cast(),
                size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                self.buf.as_mut_ptr().cast(),
                out_len,
                &mut bytes_returned,
                &mut overlapped,
            )
        };

        if ok != 0 {
            return self.finish_completed_read(cursor, bytes_returned);
        }

        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            if err == ERROR_HANDLE_EOF {
                return Ok(UsnWaitOutcome::Changes(cursor.clone(), Vec::new()));
            }
            return Err(map_win32_error(err, "FSCTL_READ_USN_JOURNAL"));
        }

        let handles = [self.io_event.raw(), wake_event.raw()];
        // SAFETY: `handles` holds two valid event handles that outlive the wait.
        let wait_res =
            unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_to_millis(timeout)) };

        if wait_res == WAIT_OBJECT_0 {
            // SAFETY: `overlapped` is associated with the pending read above.
            let got = unsafe {
                GetOverlappedResult(self.volume.raw(), &overlapped, &mut bytes_returned, 1)
            };
            if got == 0 {
                let gerr = unsafe { GetLastError() };
                if gerr == ERROR_HANDLE_EOF {
                    return Ok(UsnWaitOutcome::Changes(cursor.clone(), Vec::new()));
                }
                return Err(map_win32_error(gerr, "FSCTL_READ_USN_JOURNAL overlapped"));
            }
            return self.finish_completed_read(cursor, bytes_returned);
        }

        if wait_res == WAIT_OBJECT_0 + 1 || wait_res == WAIT_TIMEOUT {
            // Mandatory cancellation handshake: regardless of whether CancelIoEx wins the race
            // or the read completed just before cancellation, GetOverlappedResult(bWait=TRUE)
            // blocks until the kernel releases `overlapped` and `self.buf`.
            unsafe {
                CancelIoEx(self.volume.raw(), &overlapped);
            }
            let mut cancelled_bytes: u32 = 0;
            // SAFETY: `overlapped` is a pending overlapped operation on `self.volume`.
            let got = unsafe {
                GetOverlappedResult(self.volume.raw(), &overlapped, &mut cancelled_bytes, 1)
            };
            let cancel_err = if got == 0 {
                unsafe { GetLastError() }
            } else {
                0
            };

            if wait_res == WAIT_OBJECT_0 + 1 {
                // Idempotent from the caller's cursor: replaying `cursor.next_usn` loses nothing.
                return Ok(UsnWaitOutcome::Woken);
            }

            if got != 0 {
                if cancelled_bytes >= 8 {
                    return self.finish_completed_read(cursor, cancelled_bytes);
                }
                return Ok(UsnWaitOutcome::TimedOut);
            }
            if cancel_err == ERROR_OPERATION_ABORTED || cancel_err == ERROR_HANDLE_EOF {
                return Ok(UsnWaitOutcome::TimedOut);
            }
            return Err(map_win32_error(
                cancel_err,
                "FSCTL_READ_USN_JOURNAL cancel drain",
            ));
        }

        // Unexpected wait failure (e.g. WAIT_FAILED): still cancel and drain pending I/O before
        // `overlapped` or `self.buf` can go out of scope.
        unsafe {
            CancelIoEx(self.volume.raw(), &overlapped);
        }
        let mut drained_bytes: u32 = 0;
        // SAFETY: `overlapped` is still owned by this pending operation.
        unsafe {
            GetOverlappedResult(self.volume.raw(), &overlapped, &mut drained_bytes, 1);
        }
        let werr = unsafe { GetLastError() };
        Err(UsnUnavailableReason::Io(format!(
            "WaitForMultipleObjects failed: result {wait_res}, {}",
            io::Error::from_raw_os_error(werr as i32)
        )))
    }

    fn finish_completed_read(
        &self,
        cursor: &UsnJournalCursor,
        bytes_returned: u32,
    ) -> Result<UsnWaitOutcome, UsnUnavailableReason> {
        let (next_cursor, events) = parse_usn_read_buffer(&self.buf, bytes_returned, cursor)?;
        Ok(UsnWaitOutcome::Changes(next_cursor, events))
    }
}

fn parse_usn_read_buffer(
    buf: &[u64],
    bytes_returned: u32,
    cursor: &UsnJournalCursor,
) -> Result<(UsnJournalCursor, Vec<UsnRecordEvent>), UsnUnavailableReason> {
    let out_len = size_of_val(buf) as u32;
    if bytes_returned > out_len {
        return Err(UsnUnavailableReason::Io(format!(
            "FSCTL_READ_USN_JOURNAL returned {bytes_returned} bytes exceeding buffer {out_len}"
        )));
    }
    if bytes_returned < 8 {
        return Ok((cursor.clone(), Vec::new()));
    }

    // SAFETY: `buf` is valid for `out_len` bytes and `bytes_returned <= out_len` was checked above.
    let byte_slice =
        unsafe { slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes_returned as usize) };
    let (next_cursor, batch) = parse_usn_records(byte_slice);
    let updated_cursor = UsnJournalCursor {
        journal_id: cursor.journal_id,
        next_usn: next_cursor.unwrap_or(cursor.next_usn),
    };
    let events = batch
        .into_iter()
        .filter_map(|(reason, entry, created)| {
            let event = usn_record_to_event(reason, entry)?;
            Some(match (event, created) {
                (UsnRecordEvent::Create(entry), Some(ts)) => UsnRecordEvent::CreatedAt(entry, ts),
                (event, _) => event,
            })
        })
        .collect();
    Ok((updated_cursor, events))
}

fn query_usn_journal(volume: &OwnedHandle) -> Result<USN_JOURNAL_DATA_V0, UsnUnavailableReason> {
    let mut journal = USN_JOURNAL_DATA_V0::default();
    let mut bytes_returned: u32 = 0;
    // SAFETY: `volume` is an open NTFS volume handle and `journal` is properly sized/aligned.
    let ok = unsafe {
        DeviceIoControl(
            volume.raw(),
            FSCTL_QUERY_USN_JOURNAL,
            ptr::null(),
            0,
            (&mut journal as *mut USN_JOURNAL_DATA_V0).cast(),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut bytes_returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(map_win32_error(err, "FSCTL_QUERY_USN_JOURNAL"));
    }
    if (bytes_returned as usize) < size_of::<USN_JOURNAL_DATA_V0>() {
        return Err(UsnUnavailableReason::Io(format!(
            "FSCTL_QUERY_USN_JOURNAL returned short buffer: {bytes_returned} bytes"
        )));
    }
    Ok(journal)
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), UsnUnavailableReason> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(UsnUnavailableReason::Io("cancelled".into()));
    }
    Ok(())
}

/// Enumerates all non-reparse MFT entries on `volume_root` via `FSCTL_ENUM_USN_DATA`
/// using overlapped I/O with 256 KiB batches and responsive cancellation.
pub fn snapshot_ntfs_volume(
    volume_root: &str,
    cancel: Option<&AtomicBool>,
) -> Result<UsnSnapshot, UsnUnavailableReason> {
    check_cancelled(cancel)?;
    let (root_path, device_path) = normalize_volume_root(volume_root)?;
    ensure_ntfs_volume(&root_path)?;
    let volume = open_volume_device_overlapped(&device_path)?;
    let io_event = create_manual_reset_event()
        .map_err(|e| UsnUnavailableReason::Io(format!("CreateEventW(io_event): {e}")))?;
    let journal = query_usn_journal_overlapped(&volume, io_event.raw())?;

    let mut enum_data = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        HighUsn: journal.NextUsn,
    };
    // Back the 256 KiB output buffer with `u64` words so the leading USN/FRN cursor is 8-byte aligned.
    let mut buf = vec![0u64; USN_ENUM_BUFFER_U64_LEN];
    let cursor = UsnJournalCursor {
        journal_id: journal.UsnJournalID,
        next_usn: journal.NextUsn,
    };
    let mut snapshot = UsnSnapshot::new(root_path, cursor);
    let mut utf16_buf: Vec<u16> = Vec::with_capacity(256);

    while let Some(bytes_returned) =
        enum_usn_batch_overlapped(&volume, io_event.raw(), &enum_data, &mut buf, cancel)?
    {
        // SAFETY: `buf` is valid for `out_len` bytes and `bytes_returned <= out_len` was checked.
        let byte_slice =
            unsafe { slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes_returned as usize) };
        let next_cursor = append_usn_buffer_to_snapshot(byte_slice, &mut snapshot, &mut utf16_buf);

        let Some(next_frn) = next_cursor else {
            break;
        };
        // FSCTL_ENUM_USN_DATA stores the next StartFileReferenceNumber (unsigned 64-bit) in the first 8 bytes.
        let next_start = next_frn as u64;
        if next_start == enum_data.StartFileReferenceNumber {
            break;
        }
        enum_data.StartFileReferenceNumber = next_start;
    }

    snapshot.shrink_to_fit();
    Ok(snapshot)
}

/// Runs one `FSCTL_ENUM_USN_DATA` batch on an overlapped handle, polling `io_event` in 50 ms
/// intervals while I/O is pending so `cancel` aborts promptly even on sleeping HDDs.
///
/// Returns `Ok(None)` on end-of-journal, `Ok(Some(bytes))` for a non-empty batch, or `Err`.
/// Every pending I/O is cancelled and drained via `GetOverlappedResult(..., TRUE)` before
/// returning, so stack `OVERLAPPED` and `buf` are never referenced by the kernel on exit.
fn enum_usn_batch_overlapped(
    volume: &OwnedHandle,
    io_event: HANDLE,
    enum_data: &MFT_ENUM_DATA_V0,
    buf: &mut [u64],
    cancel: Option<&AtomicBool>,
) -> Result<Option<u32>, UsnUnavailableReason> {
    check_cancelled(cancel)?;
    // SAFETY: `io_event` is a valid manual-reset event handle owned by the caller.
    unsafe {
        ResetEvent(io_event);
    }
    let out_len = size_of_val(buf) as u32;
    let mut bytes_returned: u32 = 0;
    let mut overlapped = OVERLAPPED {
        hEvent: io_event,
        ..Default::default()
    };

    // SAFETY: `volume` is an overlapped volume handle; `enum_data`, `overlapped`, and `buf` stay
    // alive on the stack until the operation completes or is drained below.
    let ok = unsafe {
        DeviceIoControl(
            volume.raw(),
            FSCTL_ENUM_USN_DATA,
            (enum_data as *const MFT_ENUM_DATA_V0).cast(),
            size_of::<MFT_ENUM_DATA_V0>() as u32,
            buf.as_mut_ptr().cast(),
            out_len,
            &mut bytes_returned,
            &mut overlapped,
        )
    };

    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_HANDLE_EOF {
            return Ok(None);
        }
        if err != ERROR_IO_PENDING {
            return Err(map_win32_error(err, "FSCTL_ENUM_USN_DATA"));
        }

        loop {
            // SAFETY: `io_event` is valid and remains open in the caller's scope.
            let wait_res = unsafe { WaitForSingleObject(io_event, USN_ENUM_POLL_INTERVAL_MS) };
            if wait_res == WAIT_OBJECT_0 {
                // SAFETY: `bWait = TRUE` waits for kernel completion so buffers can be read safely.
                let got = unsafe {
                    GetOverlappedResult(volume.raw(), &overlapped, &mut bytes_returned, 1)
                };
                if got == 0 {
                    let gerr = unsafe { GetLastError() };
                    if gerr == ERROR_HANDLE_EOF {
                        return Ok(None);
                    }
                    return Err(map_win32_error(gerr, "FSCTL_ENUM_USN_DATA overlapped"));
                }
                break;
            }

            let cancelled = cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
            if cancelled || wait_res != WAIT_TIMEOUT {
                // Mandatory cancellation handshake: wait until the kernel releases
                // `overlapped` and `buf` before returning from this stack frame.
                unsafe {
                    CancelIoEx(volume.raw(), &overlapped);
                }
                let mut drained_bytes: u32 = 0;
                // SAFETY: `overlapped` belongs to the pending enumeration above.
                unsafe {
                    GetOverlappedResult(volume.raw(), &overlapped, &mut drained_bytes, 1);
                }
                if cancelled {
                    return Err(UsnUnavailableReason::Io("cancelled".into()));
                }
                let werr = if wait_res == WAIT_FAILED {
                    unsafe { GetLastError() }
                } else {
                    0
                };
                return Err(UsnUnavailableReason::Io(format!(
                    "WaitForSingleObject failed during FSCTL_ENUM_USN_DATA: result {wait_res}, {}",
                    io::Error::from_raw_os_error(werr as i32)
                )));
            }
        }
    }

    if bytes_returned > out_len {
        return Err(UsnUnavailableReason::Io(format!(
            "FSCTL_ENUM_USN_DATA returned {bytes_returned} bytes exceeding buffer {out_len}"
        )));
    }
    if bytes_returned <= 8 {
        return Ok(None);
    }
    Ok(Some(bytes_returned))
}

/// Performs a single non-blocking `FSCTL_READ_USN_JOURNAL` poll starting at `cursor`.
pub fn read_ntfs_usn_changes(
    volume_root: &str,
    cursor: &UsnJournalCursor,
    reason_mask: u32,
) -> Result<(UsnJournalCursor, Vec<UsnRecordEvent>), UsnUnavailableReason> {
    let (root_path, device_path) = normalize_volume_root(volume_root)?;
    ensure_ntfs_volume(&root_path)?;
    let volume = open_volume_device(&device_path)?;
    let journal = query_usn_journal(&volume)?;
    if journal.UsnJournalID != cursor.journal_id {
        return Err(UsnUnavailableReason::JournalInactive);
    }

    let read_data = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: cursor.next_usn,
        ReasonMask: reason_mask,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: cursor.journal_id,
    };
    let mut buf = vec![0u64; USN_BUFFER_U64_LEN];
    let out_len = (buf.len() * size_of::<u64>()) as u32;
    let mut bytes_returned: u32 = 0;

    // SAFETY: `volume` is valid, `read_data` is repr(C) and initialized, and `buf` holds `out_len` bytes.
    let ok = unsafe {
        DeviceIoControl(
            volume.raw(),
            FSCTL_READ_USN_JOURNAL,
            (&read_data as *const READ_USN_JOURNAL_DATA_V0).cast(),
            size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
            buf.as_mut_ptr().cast(),
            out_len,
            &mut bytes_returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_HANDLE_EOF {
            return Ok((cursor.clone(), Vec::new()));
        }
        return Err(map_win32_error(err, "FSCTL_READ_USN_JOURNAL"));
    }
    parse_usn_read_buffer(&buf, bytes_returned, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_volume_root_accepts_drive_forms_and_rejects_invalid() {
        assert_eq!(
            normalize_volume_root("d:").unwrap(),
            ("D:\\".to_string(), r"\\.\D:".to_string())
        );
        assert_eq!(
            normalize_volume_root("c:\\").unwrap(),
            ("C:\\".to_string(), r"\\.\C:".to_string())
        );
        assert_eq!(
            normalize_volume_root("E:/").unwrap(),
            ("E:\\".to_string(), r"\\.\E:".to_string())
        );

        for invalid in ["", "C", "C:\\Windows", "\\\\server\\share", "1:\\"] {
            assert!(
                matches!(
                    normalize_volume_root(invalid),
                    Err(UsnUnavailableReason::Io(_))
                ),
                "expected Io error for {invalid:?}"
            );
        }
    }

    #[test]
    fn invalid_volume_fails_before_accessing_a_device() {
        assert!(matches!(snapshot_ntfs_volume("invalid", None),
            Err(UsnUnavailableReason::Io(message)) if message.contains("invalid Windows volume root")));
    }

    #[test]
    fn cancellation_precedes_volume_validation() {
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            snapshot_ntfs_volume("invalid", Some(&cancelled)),
            Err(UsnUnavailableReason::Io("cancelled".into()))
        );
    }
}
