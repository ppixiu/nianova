//! Native Windows auto-launch integration backed by `HKCU\...\CurrentVersion\Run`.

use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::ptr;

use nianova_ext_sdk::{NianovaError, Result};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

const DEFAULT_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        // SAFETY: `OwnedRegKey` exclusively owns a valid registry key handle.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

/// Manages launch-at-login registration for the current user.
pub struct AutoLaunchBackend {
    subkey: String,
    app_name: String,
    command: String,
}

impl AutoLaunchBackend {
    /// Builds an auto-launch handle targeting `app_path` with `args`.
    pub fn new(app_name: &str, app_path: &Path, args: &[&str]) -> Result<Self> {
        Self::with_registry_subkey(DEFAULT_RUN_SUBKEY, app_name, app_path, args)
    }

    /// Builds an auto-launch handle writing to a custom HKCU registry subkey
    /// (useful for isolated tests that must not touch the real `Run` key).
    #[doc(hidden)]
    pub fn with_registry_subkey(
        subkey: impl Into<String>,
        app_name: &str,
        app_path: &Path,
        args: &[&str],
    ) -> Result<Self> {
        let subkey = subkey.into();
        if subkey.trim().is_empty() || subkey.contains('\0') {
            return Err(NianovaError::InvalidInput(
                "auto-launch registry subkey must be non-empty and contain no NUL".into(),
            ));
        }
        if app_name.trim().is_empty() || app_name.contains('\0') {
            return Err(NianovaError::InvalidInput(
                "auto-launch app name must be non-empty and contain no NUL".into(),
            ));
        }
        let app_path_str = app_path.to_str().ok_or_else(|| {
            NianovaError::InvalidInput(format!(
                "auto-launch path is not valid UTF-8: {}",
                app_path.display()
            ))
        })?;
        let command = build_command_line(app_path_str, args)?;
        Ok(Self {
            subkey,
            app_name: app_name.to_owned(),
            command,
        })
    }

    /// Returns whether launch-at-login is currently enabled.
    pub fn is_enabled(&self) -> Result<bool> {
        let subkey_w = to_wide(&self.subkey)?;
        let name_w = to_wide(&self.app_name)?;
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: opening the Run subkey read-only.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status != ERROR_SUCCESS || hkey.is_null() {
            return Err(reg_error("RegOpenKeyExW", status));
        }
        let key = OwnedRegKey(hkey);

        let mut value_type: u32 = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: sizing query with null output buffer on an open key.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_w.as_ptr(),
                ptr::null(),
                &mut value_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status != ERROR_SUCCESS {
            return Err(reg_error("RegQueryValueExW(size)", status));
        }
        if byte_len == 0 {
            return Ok(false);
        }

        let elem_count = (byte_len as usize).div_ceil(std::mem::size_of::<u16>());
        let mut buf = vec![0u16; elem_count.max(1)];
        let mut actual_bytes = byte_len;
        // SAFETY: `buf` holds at least `byte_len` bytes and stays alive for the call.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_w.as_ptr(),
                ptr::null(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status != ERROR_SUCCESS {
            return Err(reg_error("RegQueryValueExW", status));
        }

        if value_type == REG_SZ || value_type == REG_EXPAND_SZ {
            let units = (actual_bytes as usize / std::mem::size_of::<u16>()).min(buf.len());
            let slice = &buf[..units];
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            Ok(!slice[..end].is_empty())
        } else {
            Ok(actual_bytes > 0)
        }
    }

    /// Enables or disables launch-at-login.
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        if !enabled {
            return self.disable();
        }
        let subkey_w = to_wide(&self.subkey)?;
        let name_w = to_wide(&self.app_name)?;
        let value_w = to_wide(&self.command)?;
        let byte_len = u32::try_from(value_w.len() * std::mem::size_of::<u16>()).map_err(|_| {
            NianovaError::InvalidInput("auto-launch command line is too long".into())
        })?;

        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: creating or opening the configured HKCU Run subkey for write.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                ptr::null(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS || hkey.is_null() {
            return Err(reg_error("RegCreateKeyExW", status));
        }
        let key = OwnedRegKey(hkey);
        // SAFETY: `key` is open with KEY_SET_VALUE and buffers are NUL-terminated.
        let status = unsafe {
            RegSetValueExW(
                key.0,
                name_w.as_ptr(),
                0,
                REG_SZ,
                value_w.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(reg_error("RegSetValueExW", status));
        }
        Ok(())
    }

    fn disable(&self) -> Result<()> {
        let subkey_w = to_wide(&self.subkey)?;
        let name_w = to_wide(&self.app_name)?;
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: opening the Run subkey for value deletion.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS || hkey.is_null() {
            return Err(reg_error("RegOpenKeyExW", status));
        }
        let key = OwnedRegKey(hkey);
        // SAFETY: deleting named value if present on an open key.
        let status = unsafe { RegDeleteValueW(key.0, name_w.as_ptr()) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            return Err(reg_error("RegDeleteValueW", status));
        }
        Ok(())
    }
}

fn reg_error(op: &str, status: u32) -> NianovaError {
    NianovaError::Platform(format!("{op} failed with Win32 error {status}"))
}

fn to_wide(s: &str) -> Result<Vec<u16>> {
    if s.contains('\0') {
        return Err(NianovaError::InvalidInput(format!(
            "string contains embedded NUL: {s:?}"
        )));
    }
    Ok(std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(Some(0))
        .collect())
}

/// Formats the Run command line using the same rules as `auto-launch` on Windows:
/// the executable is always wrapped in one pair of quotes (a single pre-existing
/// surrounding quote pair is stripped first) and arguments follow CRT escaping.
fn build_command_line(app_path: &str, args: &[&str]) -> Result<String> {
    let stripped = app_path
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(app_path);
    if stripped.is_empty() || stripped.contains(['\0', '"']) {
        return Err(NianovaError::InvalidInput(
            "app_path must be nonempty and contain no embedded quotes or NUL characters".into(),
        ));
    }
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(NianovaError::InvalidInput(
            "startup arguments cannot contain NUL characters".into(),
        ));
    }

    let mut command = format!("\"{stripped}\"");
    for arg in args {
        command.push(' ');
        push_quoted_arg(&mut command, arg);
    }
    Ok(command)
}

fn push_quoted_arg(command: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        command.push_str(arg);
        return;
    }

    command.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        let count = if ch == '"' {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        command.extend(std::iter::repeat_n('\\', count));
        command.push(ch);
        backslashes = 0;
    }
    command.extend(std::iter::repeat_n('\\', backslashes * 2));
    command.push('"');
}
