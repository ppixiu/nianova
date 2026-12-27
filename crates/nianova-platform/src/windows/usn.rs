//! Windows NTFS USN Change Journal and MFT enumeration backend.

use std::ffi::OsString;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_JOURNAL_DELETE_IN_PROGRESS,
    ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE, GENERIC_READ, GetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetVolumeInformationW,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};

use crate::usn::{
    UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnUnavailableReason,
    append_usn_buffer_to_snapshot, parse_usn_records, usn_record_to_event,
};
use crate::windows::{OwnedHandle, to_wide_null};

const USN_BUFFER_U64_LEN: usize = (64 * 1024) / size_of::<u64>();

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
        ERROR_JOURNAL_NOT_ACTIVE
        | ERROR_JOURNAL_DELETE_IN_PROGRESS
        | ERROR_JOURNAL_ENTRY_DELETED => UsnUnavailableReason::JournalInactive,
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
    let wide = to_wide_null(device_path).map_err(|e| UsnUnavailableReason::Io(e.to_string()))?;
    // SAFETY: `wide` is NUL-terminated UTF-16; shares read/write/delete for live volumes.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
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

/// Enumerates all non-reparse MFT entries on `volume_root` via `FSCTL_ENUM_USN_DATA`.
pub fn snapshot_ntfs_volume(
    volume_root: &str,
    cancel: Option<&AtomicBool>,
) -> Result<UsnSnapshot, UsnUnavailableReason> {
    check_cancelled(cancel)?;
    let (root_path, device_path) = normalize_volume_root(volume_root)?;
    ensure_ntfs_volume(&root_path)?;
    let volume = open_volume_device(&device_path)?;
    let journal = query_usn_journal(&volume)?;

    let mut enum_data = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        HighUsn: journal.NextUsn,
    };
    // Back the 64 KiB output buffer with `u64` words so the leading USN/FRN cursor is 8-byte aligned.
    let mut buf = vec![0u64; USN_BUFFER_U64_LEN];
    let out_len = (buf.len() * size_of::<u64>()) as u32;
    let cursor = UsnJournalCursor {
        journal_id: journal.UsnJournalID,
        next_usn: journal.NextUsn,
    };
    let mut snapshot = UsnSnapshot::new(root_path, cursor);
    let mut utf16_buf: Vec<u16> = Vec::with_capacity(256);

    loop {
        check_cancelled(cancel)?;
        let mut bytes_returned: u32 = 0;
        // SAFETY: `volume` is valid, `enum_data` is repr(C) and initialized, and `buf` holds `out_len` bytes.
        let ok = unsafe {
            DeviceIoControl(
                volume.raw(),
                FSCTL_ENUM_USN_DATA,
                (&enum_data as *const MFT_ENUM_DATA_V0).cast(),
                size_of::<MFT_ENUM_DATA_V0>() as u32,
                buf.as_mut_ptr().cast(),
                out_len,
                &mut bytes_returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_HANDLE_EOF {
                break;
            }
            return Err(map_win32_error(err, "FSCTL_ENUM_USN_DATA"));
        }
        if bytes_returned > out_len {
            return Err(UsnUnavailableReason::Io(format!(
                "FSCTL_ENUM_USN_DATA returned {bytes_returned} bytes exceeding buffer {out_len}"
            )));
        }
        if bytes_returned <= 8 {
            break;
        }

        // SAFETY: `buf` is valid for `out_len` bytes and `bytes_returned <= out_len` was checked above.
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
