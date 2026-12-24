//! Linux placeholder implementations of Nianova platform traits.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use nianova_ext_sdk::{FileEntry, NianovaError, Result};
use raw_window_handle::HasWindowHandle;

use crate::traits::{
    AppDirsBackend, ClipboardBackend, ClipboardListenerGuard, ClipboardPayload,
    ClipboardReadOutcome, FileOpsBackend, PlatformWindowShim, SingleInstanceGuard,
    ThumbnailProvider,
};
use crate::types::PhysRect;
use crate::usn::{UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnUnavailableReason};

const NOT_IMPLEMENTED: &str = "not implemented on this platform yet";

#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxAppDirs;

impl AppDirsBackend for LinuxAppDirs {
    fn user_data_base_dir(&self) -> Option<PathBuf> {
        dirs::data_dir()
    }

    fn machine_data_base_dir(&self) -> Option<PathBuf> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxWindowShim;

impl PlatformWindowShim for LinuxWindowShim {
    fn extract_hwnd(_window: &impl HasWindowHandle) -> Option<isize> {
        None
    }

    fn read_ex_style_flags(_hwnd: isize) -> (bool, bool) {
        (false, false)
    }

    fn set_window_bounds_phys(_hwnd: isize, _rect: PhysRect, _ensure_topmost: bool) -> bool {
        false
    }

    fn get_window_rect_phys(_hwnd: isize) -> Option<PhysRect> {
        None
    }

    fn force_foreground(_hwnd: isize) -> bool {
        false
    }

    fn hide_window(_hwnd: isize) {}

    fn dpi_for_window(_hwnd: isize) -> u32 {
        96
    }

    fn monitor_work_area_and_dpi_for_hwnd(_hwnd: isize) -> (PhysRect, u32) {
        (Self::primary_work_area(), 96)
    }

    fn monitor_work_area_and_dpi_for_point(_x: i32, _y: i32) -> (PhysRect, u32) {
        (Self::primary_work_area(), 96)
    }

    fn primary_work_area() -> PhysRect {
        PhysRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        }
    }

    fn working_set_mb() -> Option<f64> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxFileOps;

impl FileOpsBackend for LinuxFileOps {
    fn open_path(&self, _path: &Path) -> Result<()> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn reveal_in_explorer(&self, _path: &Path) -> Result<()> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn move_to_trash(&self, _path: &Path) -> Result<()> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn rename_path(&self, _path: &Path, _new_name: &str) -> Result<PathBuf> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn discover_installed_apps(&self) -> Vec<FileEntry> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxThumbnailProvider;

impl ThumbnailProvider for LinuxThumbnailProvider {
    fn thumbnail_png(&self, path: &Path, size_px: u32) -> Result<Option<Vec<u8>>> {
        crate::thumbnail::fallback_thumbnail_png(path, size_px)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxClipboard;

impl ClipboardBackend for LinuxClipboard {
    fn sequence_number(&self) -> u32 {
        0
    }

    fn read(&self) -> Result<ClipboardReadOutcome> {
        Ok(ClipboardReadOutcome::Unsupported)
    }

    fn write(&self, _payload: &ClipboardPayload) -> Result<u32> {
        Err(NianovaError::Platform(
            "clipboard not implemented on this platform".into(),
        ))
    }

    fn foreground_window(&self) -> Option<isize> {
        None
    }

    fn paste_to_window(&self, _target_hwnd: Option<isize>) -> Result<bool> {
        Ok(false)
    }

    fn start_listener(
        &self,
        _on_change: Box<dyn Fn(u32) + Send + Sync>,
    ) -> Result<ClipboardListenerGuard> {
        Err(NianovaError::Platform(
            "clipboard not implemented on this platform".into(),
        ))
    }
}

pub(crate) struct LinuxSingleInstance;

pub fn try_acquire_single_instance(_data_root: &Path) -> Result<Option<SingleInstanceGuard>> {
    Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
}

pub fn current_pid() -> u32 {
    std::process::id()
}

pub fn wait_for_pid_exit(_pid: u32, _timeout: Duration) -> Result<bool> {
    Ok(true)
}

pub fn spawn_detached(_exe: &Path, _args: &[String], _workdir: Option<&Path>) -> Result<()> {
    Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
}

pub fn spawn_elevated_detached(
    _exe: &Path,
    _args: &[String],
    _workdir: Option<&Path>,
) -> Result<bool> {
    Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
}

pub fn is_dir_writable(_dir: &Path) -> bool {
    false
}

pub fn requires_elevation_for_dir(_dir: &Path) -> bool {
    false
}

pub fn query_installed_app_info(_exe_dir: &Path) -> Option<crate::traits::InstalledAppInfo> {
    None
}

pub fn current_user_sid_string() -> Result<String> {
    Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
}

pub struct LinuxIpcStream;

impl LinuxIpcStream {
    pub fn connect(_pipe_name: &str, _timeout_ms: u32) -> Result<Self> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }

    pub fn set_io_timeout(&self, _timeout: Option<Duration>) -> Result<()> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }
}

impl Read for LinuxIpcStream {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Unsupported, NOT_IMPLEMENTED))
    }
}

impl Write for LinuxIpcStream {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Unsupported, NOT_IMPLEMENTED))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct LinuxIpcListener {
    pipe_name: String,
}

impl LinuxIpcListener {
    pub fn bind(_pipe_name: &str, _allowed_sid: Option<&str>) -> Result<Self> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn accept(&self) -> Result<LinuxIpcStream> {
        Err(NianovaError::Platform(NOT_IMPLEMENTED.into()))
    }
}

pub fn snapshot_ntfs_volume(
    _volume_root: &str,
    _cancel: Option<&AtomicBool>,
) -> std::result::Result<UsnSnapshot, UsnUnavailableReason> {
    Err(UsnUnavailableReason::UnsupportedPlatform)
}

pub fn read_ntfs_usn_changes(
    _volume_root: &str,
    _cursor: &UsnJournalCursor,
    _reason_mask: u32,
) -> std::result::Result<(UsnJournalCursor, Vec<UsnRecordEvent>), UsnUnavailableReason> {
    Err(UsnUnavailableReason::UnsupportedPlatform)
}
