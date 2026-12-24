//! Platform-neutral local IPC primitives with strict endpoint and ACL validation.

use std::io::{self, Read, Write};
use std::time::Duration;

use nianova_ext_sdk::{NianovaError, Result};

const MAX_PIPE_NAME_LEN: usize = 128;
const MAX_SID_LEN: usize = 184;

/// Default bounded per-operation read/write timeout applied to newly connected or accepted streams.
pub const DEFAULT_IPC_IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Explicit Named Pipe client access mask in SDDL hex form:
/// `FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_EA | FILE_WRITE_EA | FILE_READ_ATTRIBUTES |
/// FILE_WRITE_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE` (`0x0012019B`).
///
/// Intentionally omits `FILE_CREATE_PIPE_INSTANCE` (`0x0004`) so authorized clients cannot squat
/// additional server instances.
pub const PIPE_CLIENT_SDDL_MASK: &str = "0x0012019B";

const REJECTED_BROAD_SIDS: &[&str] = &[
    "S-1-1-0",      // Everyone
    "S-1-5-7",      // Anonymous Logon
    "S-1-5-32-545", // BUILTIN\Users
];

/// Validates a local IPC pipe name.
///
/// Permits only non-empty ASCII alphanumeric characters, `.`, `_`, and `-` (up to 128 bytes),
/// rejecting path separators, `..`, and NUL bytes to prevent namespace traversal.
pub fn validate_pipe_name(pipe_name: &str) -> Result<&str> {
    if pipe_name.is_empty() {
        return Err(NianovaError::InvalidInput(
            "pipe name cannot be empty".into(),
        ));
    }
    if pipe_name.len() > MAX_PIPE_NAME_LEN {
        return Err(NianovaError::InvalidInput(format!(
            "pipe name exceeds maximum length of {MAX_PIPE_NAME_LEN} bytes"
        )));
    }
    if pipe_name.contains("..") {
        return Err(NianovaError::InvalidInput(format!(
            "pipe name cannot contain '..': {pipe_name:?}"
        )));
    }
    if !pipe_name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(NianovaError::InvalidInput(format!(
            "pipe name contains invalid characters: {pipe_name:?}"
        )));
    }
    Ok(pipe_name)
}

/// Validates a Windows SID string strictly (`S-<digits>-<digits>(-<digits>)+`, max 184 chars).
///
/// Prevents SDDL injection by allowing only uppercase `S-`, ASCII digits, and `-` separators, and
/// rejects broad well-known principals (`S-1-1-0`, `S-1-5-7`, `S-1-5-32-545`) as defense in depth.
pub fn validate_sid_string(sid: &str) -> Result<&str> {
    if sid.is_empty() {
        return Err(NianovaError::InvalidInput(
            "SID string cannot be empty".into(),
        ));
    }
    if sid.len() > MAX_SID_LEN {
        return Err(NianovaError::InvalidInput(format!(
            "SID string exceeds maximum length of {MAX_SID_LEN} bytes"
        )));
    }
    let Some(rest) = sid.strip_prefix("S-") else {
        return Err(NianovaError::InvalidInput(format!(
            "SID string must start with 'S-': {sid:?}"
        )));
    };
    let mut part_count = 0usize;
    for part in rest.split('-') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(NianovaError::InvalidInput(format!(
                "SID string contains invalid segment {part:?} in {sid:?}"
            )));
        }
        part_count += 1;
    }
    if part_count < 3 {
        return Err(NianovaError::InvalidInput(format!(
            "SID string must match S-<rev>-<auth>-<subauth>...: {sid:?}"
        )));
    }
    if REJECTED_BROAD_SIDS.contains(&sid) {
        return Err(NianovaError::InvalidInput(format!(
            "SID string refers to a broad principal and is disallowed: {sid:?}"
        )));
    }
    Ok(sid)
}

/// Builds a protected Named Pipe DACL SDDL string granting access only to:
/// - `SY` (`NT AUTHORITY\SYSTEM`) — Generic All
/// - `BA` (`BUILTIN\Administrators`) — Generic All
/// - `allowed_sid` (the authorized user SID) — explicit mask `0x0012019B` (no
///   `FILE_CREATE_PIPE_INSTANCE`)
pub fn build_pipe_sddl(allowed_sid: &str) -> Result<String> {
    let sid = validate_sid_string(allowed_sid)?;
    Ok(format!(
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;{PIPE_CLIENT_SDDL_MASK};;;{sid})"
    ))
}

/// Returns the current process user's SID string (e.g. `S-1-5-21-...`).
pub fn current_user_sid_string() -> Result<String> {
    #[cfg(target_os = "windows")]
    {
        crate::windows::ipc::current_user_sid_string()
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::current_user_sid_string()
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::current_user_sid_string()
    }
}

/// Bidirectional byte-stream connection over a local platform IPC endpoint.
///
/// On Windows, pipe handles use `FILE_FLAG_OVERLAPPED` so `Read`/`Write` enforce bounded per-call
/// timeouts (defaulting to [`DEFAULT_IPC_IO_TIMEOUT`]) via `WaitForSingleObject` + `CancelIoEx`,
/// returning [`io::ErrorKind::TimedOut`] instead of stalling threads indefinitely.
pub struct PlatformIpcStream {
    #[cfg(target_os = "windows")]
    inner: crate::windows::ipc::WindowsIpcStream,
    #[cfg(target_os = "macos")]
    inner: crate::macos::MacosIpcStream,
    #[cfg(target_os = "linux")]
    inner: crate::linux::LinuxIpcStream,
}

impl PlatformIpcStream {
    /// Connects to an existing local IPC endpoint named `pipe_name`, waiting up to `timeout_ms`
    /// milliseconds when all server instances are busy.
    pub fn connect(pipe_name: &str, timeout_ms: u32) -> Result<Self> {
        let valid = validate_pipe_name(pipe_name)?;
        #[cfg(target_os = "windows")]
        let inner = crate::windows::ipc::WindowsIpcStream::connect(valid, timeout_ms)?;
        #[cfg(target_os = "macos")]
        let inner = crate::macos::MacosIpcStream::connect(valid, timeout_ms)?;
        #[cfg(target_os = "linux")]
        let inner = crate::linux::LinuxIpcStream::connect(valid, timeout_ms)?;
        Ok(Self { inner })
    }

    /// Configures the per-operation read/write timeout for this stream.
    ///
    /// Pass `None` to disable the timeout (infinite wait).
    pub fn set_io_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.inner.set_io_timeout(timeout)
    }

    #[cfg(target_os = "windows")]
    fn from_inner(inner: crate::windows::ipc::WindowsIpcStream) -> Self {
        Self { inner }
    }

    #[cfg(target_os = "macos")]
    fn from_inner(inner: crate::macos::MacosIpcStream) -> Self {
        Self { inner }
    }

    #[cfg(target_os = "linux")]
    fn from_inner(inner: crate::linux::LinuxIpcStream) -> Self {
        Self { inner }
    }
}

impl Read for PlatformIpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for PlatformIpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Listener bound to a local IPC endpoint with an explicit access-control policy.
///
/// # Clean shutdown
/// [`Self::accept`] waits indefinitely for a client connection. To shut down cleanly without
/// hanging, set an atomic `stopping` flag, open a short-lived dummy connection with
/// [`PlatformIpcStream::connect`] using [`Self::pipe_name`], drop that client stream, and let
/// the accept loop exit once it observes `stopping == true`. Dropping the listener closes any
/// unaccepted pre-created instance handle.
pub struct PlatformIpcListener {
    #[cfg(target_os = "windows")]
    inner: crate::windows::ipc::WindowsIpcListener,
    #[cfg(target_os = "macos")]
    inner: crate::macos::MacosIpcListener,
    #[cfg(target_os = "linux")]
    inner: crate::linux::LinuxIpcListener,
}

impl PlatformIpcListener {
    /// Binds a new local IPC listener at `pipe_name`.
    ///
    /// When `allowed_sid` is `None`, the current user SID from [`current_user_sid_string`] is
    /// used. On Windows, the first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE` to
    /// prevent pipe squatting, and every instance sets `PIPE_REJECT_REMOTE_CLIENTS` and a
    /// protected DACL.
    pub fn bind(pipe_name: &str, allowed_sid: Option<&str>) -> Result<Self> {
        let valid = validate_pipe_name(pipe_name)?;
        #[cfg(target_os = "windows")]
        let inner = crate::windows::ipc::WindowsIpcListener::bind(valid, allowed_sid)?;
        #[cfg(target_os = "macos")]
        let inner = crate::macos::MacosIpcListener::bind(valid, allowed_sid)?;
        #[cfg(target_os = "linux")]
        let inner = crate::linux::LinuxIpcListener::bind(valid, allowed_sid)?;
        Ok(Self { inner })
    }

    /// Returns the validated logical pipe name.
    pub fn pipe_name(&self) -> &str {
        self.inner.pipe_name()
    }

    /// Waits for and accepts the next client connection.
    pub fn accept(&self) -> Result<PlatformIpcStream> {
        Ok(PlatformIpcStream::from_inner(self.inner.accept()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn ipc_types_are_send() {
        assert_send::<PlatformIpcStream>();
        assert_send::<PlatformIpcListener>();
    }

    #[test]
    fn validate_pipe_name_rules() {
        for valid in ["nianova-indexd", "nianova.ipc_v1-test", "A", "a.b_c-123"] {
            assert_eq!(validate_pipe_name(valid).unwrap(), valid);
        }
        let max = "x".repeat(MAX_PIPE_NAME_LEN);
        assert!(validate_pipe_name(&max).is_ok());

        let too_long = "x".repeat(MAX_PIPE_NAME_LEN + 1);
        for invalid in [
            "",
            "..",
            "a..b",
            "a/b",
            "a\\b",
            r"\\.\pipe\foo",
            "foo\0bar",
            "foo bar",
            "管道",
            &too_long,
        ] {
            assert!(
                matches!(
                    validate_pipe_name(invalid),
                    Err(NianovaError::InvalidInput(_))
                ),
                "expected InvalidInput for {invalid:?}"
            );
        }
    }

    #[test]
    fn validate_sid_and_build_sddl_prevent_injection() {
        let valid_sid = "S-1-5-21-3623811015-3361044348-30300820-1013";
        assert_eq!(validate_sid_string(valid_sid).unwrap(), valid_sid);
        assert_eq!(validate_sid_string("S-1-5-18").unwrap(), "S-1-5-18");

        let sddl = build_pipe_sddl(valid_sid).unwrap();
        assert_eq!(
            sddl,
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019B;;;S-1-5-21-3623811015-3361044348-30300820-1013)"
        );
        assert!(sddl.starts_with("D:P"));
        assert!(sddl.contains("(A;;GA;;;SY)"));
        assert!(sddl.contains("(A;;GA;;;BA)"));
        assert!(sddl.contains(&format!("(A;;0x0012019B;;;{valid_sid})")));
        assert!(!sddl.contains("GRGW"));
        assert!(!sddl.contains(";;;WD)"));
        assert!(!sddl.contains(";;;AN)"));
        assert!(!sddl.contains(";;;BU)"));

        let too_long = format!("S-1-5-{}", "1".repeat(MAX_SID_LEN));
        for invalid in [
            "",
            "s-1-5-18",
            "S-1-5",
            "S-1-5-",
            "S-1--18",
            "S-1-5-18a",
            "S-1-5-21-1000)(A;;GA;;;WD",
            "S-1-5-21-1000;OICI",
            "S-1-5-21-1000\0",
            "WD",
            " S-1-5-18",
            "S-1-1-0",
            "S-1-5-7",
            "S-1-5-32-545",
            &too_long,
        ] {
            assert!(
                matches!(
                    validate_sid_string(invalid),
                    Err(NianovaError::InvalidInput(_))
                ),
                "expected InvalidInput for SID {invalid:?}"
            );
            assert!(
                matches!(build_pipe_sddl(invalid), Err(NianovaError::InvalidInput(_))),
                "expected InvalidInput from build_pipe_sddl for {invalid:?}"
            );
        }
    }
}
