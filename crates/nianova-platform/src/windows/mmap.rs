//! Windows read-only file mapping backed by Win32 memory-mapped file APIs.

use std::io;
use std::path::Path;
use std::ptr;
use std::slice;

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, GetFileSizeEx, OPEN_EXISTING,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY,
    UnmapViewOfFile,
};

/// Owns a read-only mapping of a file's bytes for the lifetime of the value.
///
/// The file is opened with `GENERIC_READ` and `FILE_SHARE_READ` only, so other
/// writers cannot truncate or modify the file through a new handle while mapped.
pub struct ReadOnlyFileMapping {
    file: HANDLE,
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

// SAFETY: the mapped pages are read-only (`PAGE_READONLY` + `FILE_MAP_READ`) and
// all handles remain valid until `Drop`, so sharing across threads only exposes
// immutable bytes.
unsafe impl Send for ReadOnlyFileMapping {}
unsafe impl Sync for ReadOnlyFileMapping {}

impl ReadOnlyFileMapping {
    /// Opens `path` read-only and maps its full contents into memory.
    ///
    /// Zero-length files return an empty mapping without calling `CreateFileMappingW`.
    pub fn open(path: &Path) -> io::Result<Self> {
        let wide = super::path_to_wide_null(path)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        // SAFETY: `wide` is NUL-terminated UTF-16; default security attributes are used.
        let file = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if file.is_null() || file == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        let mut file_size: i64 = 0;
        // SAFETY: `file` is a valid open file handle and `file_size` is writable.
        if unsafe { GetFileSizeEx(file, &mut file_size) } == 0 {
            let err = io::Error::last_os_error();
            unsafe { CloseHandle(file) };
            return Err(err);
        }
        let Ok(len) = usize::try_from(file_size) else {
            unsafe { CloseHandle(file) };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file size {file_size} does not fit into usize"),
            ));
        };

        if len == 0 {
            return Ok(Self {
                file,
                mapping: ptr::null_mut(),
                view: MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: ptr::null_mut(),
                },
                len: 0,
            });
        }

        // SAFETY: `file` is valid and open read-only; unnamed mapping with `PAGE_READONLY`.
        let mapping =
            unsafe { CreateFileMappingW(file, ptr::null(), PAGE_READONLY, 0, 0, ptr::null()) };
        if mapping.is_null() {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(file) };
            return Err(io::Error::from_raw_os_error(err as i32));
        }

        // SAFETY: `mapping` is a valid file-mapping handle created with `PAGE_READONLY`.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            let err = unsafe { GetLastError() };
            unsafe {
                CloseHandle(mapping);
                CloseHandle(file);
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }

        Ok(Self {
            file,
            mapping,
            view,
            len,
        })
    }

    /// Borrows the mapped file contents as a byte slice.
    pub fn as_bytes(&self) -> &[u8] {
        if self.len == 0 || self.view.Value.is_null() {
            return &[];
        }
        // SAFETY: `view` maps at least `self.len` bytes for the lifetime of `self`.
        unsafe { slice::from_raw_parts(self.view.Value.cast::<u8>(), self.len) }
    }

    /// Returns the mapped file length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the mapped file is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for ReadOnlyFileMapping {
    fn drop(&mut self) {
        // SAFETY: unmap the view first, then close the mapping handle and file handle
        // in strict dependency order, each at most once.
        unsafe {
            if !self.view.Value.is_null() {
                UnmapViewOfFile(self.view);
            }
            if !self.mapping.is_null() {
                CloseHandle(self.mapping);
            }
            if !self.file.is_null() && self.file != INVALID_HANDLE_VALUE {
                CloseHandle(self.file);
            }
        }
    }
}
