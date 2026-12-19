//! macOS placeholder implementations of Nianlai platform traits.

use std::path::{Path, PathBuf};

use nianlai_ext_sdk::{FileEntry, NianlaiError, Result};
use raw_window_handle::HasWindowHandle;

use crate::traits::{
    AppDirsBackend, FileOpsBackend, PlatformWindowShim, SingleInstanceGuard, ThumbnailProvider,
};
use crate::types::PhysRect;

const NOT_IMPLEMENTED: &str = "not implemented on this platform yet";

#[derive(Clone, Copy, Debug, Default)]
pub struct MacosAppDirs;

impl AppDirsBackend for MacosAppDirs {
    fn user_data_base_dir(&self) -> Option<PathBuf> {
        dirs::data_dir()
    }

    fn machine_data_base_dir(&self) -> Option<PathBuf> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MacosWindowShim;

impl PlatformWindowShim for MacosWindowShim {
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
pub struct MacosFileOps;

impl FileOpsBackend for MacosFileOps {
    fn open_path(&self, _path: &Path) -> Result<()> {
        Err(NianlaiError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn reveal_in_explorer(&self, _path: &Path) -> Result<()> {
        Err(NianlaiError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn move_to_trash(&self, _path: &Path) -> Result<()> {
        Err(NianlaiError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn rename_path(&self, _path: &Path, _new_name: &str) -> Result<PathBuf> {
        Err(NianlaiError::Platform(NOT_IMPLEMENTED.into()))
    }

    fn discover_installed_apps(&self) -> Vec<FileEntry> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MacosThumbnailProvider;

impl ThumbnailProvider for MacosThumbnailProvider {
    fn thumbnail_png(&self, _path: &Path, _size_px: u32) -> Result<Option<Vec<u8>>> {
        Err(NianlaiError::Platform(NOT_IMPLEMENTED.into()))
    }
}

pub(crate) struct MacosSingleInstance;

pub fn try_acquire_single_instance(_data_root: &Path) -> Result<Option<SingleInstanceGuard>> {
    Err(NianlaiError::Platform(NOT_IMPLEMENTED.into()))
}
