//! Batched Win32 directory enumeration via `FindFirstFileExW` / `FindNextFileW`.

use std::io;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, FILETIME, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FIND_FIRST_EX_LARGE_FETCH, FindClose,
    FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
};

/// File and timestamp metadata returned directly from `WIN32_FIND_DATAW` (no per-entry stat).
#[derive(Clone, Debug)]
pub struct WinDirEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub is_system: bool,
    pub is_reparse_point: bool,
    pub size_bytes: u64,
    pub modified_ts: i64,
    pub created_ts: i64,
}

const FILETIME_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
const DOT_U16: u16 = b'.' as u16;

/// RAII guard for a search handle returned by `FindFirstFileExW` (closed with `FindClose`).
struct FindSearchGuard(HANDLE);

impl Drop for FindSearchGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid search handle returned by `FindFirstFileExW`.
        unsafe {
            FindClose(self.0);
        }
    }
}

fn filetime_to_unix_secs(ft: FILETIME) -> i64 {
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    ticks
        .checked_sub(FILETIME_UNIX_EPOCH_TICKS)
        .map(|t| (t / 10_000_000) as i64)
        .unwrap_or(0)
}

fn build_search_pattern(dir: &Path) -> io::Result<Vec<u16>> {
    // Resolve relative paths to a rooted path so `\\?\` verbatim conversion never produces
    // drive-relative strings. Already-prefixed paths keep their verbatim/device form.
    let raw = dir.as_os_str().to_string_lossy();
    let resolved = if raw.starts_with(r"\\") {
        // UNC or already-prefixed verbatim/device path: keep its prefix untouched.
        dir.to_path_buf()
    } else {
        std::path::absolute(dir)?
    };
    let mut s = resolved.as_os_str().to_string_lossy().replace('/', "\\");

    if let Some(body) = s.strip_prefix(r"\\?\UNC\") {
        s = format!(r"\\?\UNC\{}", trim_trailing_slashes(body));
        if !s.ends_with('\\') {
            s.push('\\');
        }
        s.push('*');
    } else if s.starts_with(r"\\?\") {
        trim_trailing_slashes_min(&mut s, 7);
        if !s.ends_with('\\') {
            s.push('\\');
        }
        s.push('*');
    } else if s.starts_with(r"\\.\") {
        trim_trailing_slashes_min(&mut s, 4);
        if !s.ends_with('\\') {
            s.push('\\');
        }
        s.push('*');
    } else if let Some(unc_body) = s.strip_prefix(r"\\") {
        let body = trim_trailing_slashes(unc_body).to_owned();
        s = format!(r"\\?\UNC\{body}\*");
    } else {
        // Drive-letter path such as `C:\...` (or `C:\` root).
        trim_trailing_slashes_min(&mut s, 3);
        let prefixed = format!(r"\\?\{s}");
        s = prefixed;
        if !s.ends_with('\\') {
            s.push('\\');
        }
        s.push('*');
    }

    if s.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory path contains embedded NUL",
        ));
    }
    Ok(s.encode_utf16().chain(std::iter::once(0)).collect())
}

fn trim_trailing_slashes(s: &str) -> &str {
    s.trim_end_matches('\\')
}

fn trim_trailing_slashes_min(s: &mut String, min_len: usize) {
    while s.len() > min_len && s.ends_with('\\') {
        s.pop();
    }
}

fn name_to_string(utf16: &[u16]) -> String {
    if utf16.iter().all(|&u| u < 0x80) {
        utf16.iter().map(|&u| u as u8 as char).collect()
    } else {
        String::from_utf16_lossy(utf16)
    }
}

/// Enumerates `dir` using `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`.
///
/// Invokes `on_entry` for every non-`.`/`..` entry; returning `false` from the callback stops
/// iteration immediately and closes the search handle via RAII. Missing or empty directories
/// (including `ERROR_FILE_NOT_FOUND` / `ERROR_NO_MORE_FILES` on open) return `Ok(())`.
pub fn read_dir_entries(
    dir: &Path,
    mut on_entry: impl FnMut(WinDirEntry) -> bool,
) -> io::Result<()> {
    let pattern = build_search_pattern(dir)?;
    let mut find_data = WIN32_FIND_DATAW::default();

    // SAFETY: `pattern` is NUL-terminated UTF-16, `find_data` is valid writable storage, and
    // `FindExInfoBasic` is supported on all target Windows versions.
    let raw = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&mut find_data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_NO_MORE_FILES {
            return Ok(());
        }
        return Err(io::Error::from_raw_os_error(err as i32));
    }

    let guard = FindSearchGuard(raw);
    loop {
        let name_end = find_data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(find_data.cFileName.len());
        let name_slice = &find_data.cFileName[..name_end];
        let is_dot = name_slice == [DOT_U16] || name_slice == [DOT_U16, DOT_U16];
        let attrs = find_data.dwFileAttributes;

        if !is_dot && (attrs & FILE_ATTRIBUTE_DEVICE) == 0 {
            let entry = WinDirEntry {
                name: name_to_string(name_slice),
                is_dir: (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0,
                is_hidden: (attrs & FILE_ATTRIBUTE_HIDDEN) != 0,
                is_system: (attrs & FILE_ATTRIBUTE_SYSTEM) != 0,
                is_reparse_point: (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0,
                size_bytes: (u64::from(find_data.nFileSizeHigh) << 32)
                    | u64::from(find_data.nFileSizeLow),
                modified_ts: filetime_to_unix_secs(find_data.ftLastWriteTime),
                created_ts: filetime_to_unix_secs(find_data.ftCreationTime),
            };
            if !on_entry(entry) {
                break;
            }
        }

        // SAFETY: `guard.0` is a live search handle and `find_data` is valid writable storage.
        if unsafe { FindNextFileW(guard.0, &mut find_data) } == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES {
                break;
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
    }

    Ok(())
}
