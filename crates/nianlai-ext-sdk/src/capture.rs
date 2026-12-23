//! Platform-independent frozen desktop capture contract.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::{NianlaiError, Result};

/// Maximum combined number of desktop pixels in one capture.
pub const MAX_CAPTURE_PIXELS: usize = 64 * 1024 * 1024;

/// A point in physical virtual-desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenPoint {
    pub x: i32,
    pub y: i32,
}

/// A rectangle in physical desktop pixels with exclusive right and bottom edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRect {
    /// Validates bounds and returns their pixel count for bounded frame allocation.
    pub fn checked_capture_pixels(self) -> Result<usize> {
        let width = i32::try_from(self.width).ok();
        let height = i32::try_from(self.height).ok();
        if self.width == 0
            || self.height == 0
            || width.and_then(|w| self.x.checked_add(w)).is_none()
            || height.and_then(|h| self.y.checked_add(h)).is_none()
        {
            return Err(NianlaiError::InvalidInput(
                "invalid capture rectangle".into(),
            ));
        }
        (self.width as usize)
            .checked_mul(self.height as usize)
            .filter(|count| *count <= MAX_CAPTURE_PIXELS)
            .ok_or_else(|| NianlaiError::InvalidInput("capture pixel limit exceeded".into()))
    }
}

/// A monitor's per-session identity, physical bounds and effective DPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenMonitor {
    pub id: u64,
    pub bounds: ScreenRect,
    pub dpi: u32,
}

/// A frozen, packed sRGB RGBA8 buffer in top-to-bottom row order.
#[derive(Clone)]
pub struct ScreenFrame {
    monitor: ScreenMonitor,
    rgba: Arc<[u8]>,
}

impl ScreenFrame {
    pub fn new(monitor: ScreenMonitor, rgba: Vec<u8>) -> Result<Self> {
        let pixels = monitor.bounds.checked_capture_pixels()?;
        if monitor.dpi == 0 || rgba.len() != pixels * 4 {
            return Err(NianlaiError::InvalidInput(
                "invalid capture frame metadata or byte count".into(),
            ));
        }
        Ok(Self {
            monitor,
            rgba: rgba.into(),
        })
    }

    pub fn monitor(&self) -> ScreenMonitor {
        self.monitor
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// Frozen frames and pointer position from a single desktop capture.
#[derive(Clone)]
pub struct ScreenSnapshot {
    frames: Arc<[ScreenFrame]>,
    cursor: ScreenPoint,
}

impl ScreenSnapshot {
    pub fn new(frames: Vec<ScreenFrame>, cursor: ScreenPoint) -> Result<Self> {
        if frames.is_empty() {
            return Err(NianlaiError::InvalidInput(
                "desktop capture contains no monitors".into(),
            ));
        }
        let mut ids = HashSet::with_capacity(frames.len());
        let mut pixels = 0;
        for frame in &frames {
            if !ids.insert(frame.monitor.id) {
                return Err(NianlaiError::InvalidInput(
                    "duplicate capture monitor".into(),
                ));
            }
            pixels += frame.rgba.len() / 4;
            if pixels > MAX_CAPTURE_PIXELS {
                return Err(NianlaiError::InvalidInput(
                    "desktop capture pixel limit exceeded".into(),
                ));
            }
        }
        Ok(Self {
            frames: frames.into(),
            cursor,
        })
    }

    pub fn frames(&self) -> &[ScreenFrame] {
        &self.frames
    }

    pub fn cursor(&self) -> ScreenPoint {
        self.cursor
    }
}

/// Permission-scoped desktop capture. Native capture may block and should run off the UI thread.
pub trait HostScreenCapture: Send + Sync {
    fn capture_desktop(&self) -> Result<ScreenSnapshot>;
}

/// Permission-scoped file export to a destination selected by the user.
pub trait HostFileExporter: Send + Sync {
    fn write_export(&self, path: &Path, bytes: &[u8]) -> Result<()>;
}
