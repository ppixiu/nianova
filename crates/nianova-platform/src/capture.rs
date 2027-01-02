//! Desktop snapshots, live region capture and scrolling for the current platform.

use std::sync::Arc;

use nianova_ext_sdk::capture::RegionScroll;
use nianova_ext_sdk::{
    HostRegionCaptureSession, NianovaError, Result, ScreenMonitor, ScreenPoint, ScreenRect,
    ScreenSnapshot, ScrollTargetStatus, WindowRegion, WindowRegionKind, WindowRegionStage,
};

/// Blocking desktop capture and scrolling in physical virtual-desktop coordinates.
pub trait ScreenCaptureBackend: Send + Sync {
    fn capture_desktop(&self) -> Result<ScreenSnapshot>;

    fn detect_window_regions(
        &self,
        _window_id: u64,
        _window_bounds: ScreenRect,
    ) -> Result<Vec<ScreenRect>> {
        Ok(Vec::new())
    }

    /// Probe regions around a physical hover point in the supplied frozen root.
    /// Call off the UI thread. Legacy backends provide rectangles in the native stage.
    fn probe_window_regions(
        &self,
        window_id: u64,
        window_bounds: ScreenRect,
        _point: ScreenPoint,
        stage: WindowRegionStage,
    ) -> Result<Vec<WindowRegion>> {
        if stage == WindowRegionStage::Accessibility {
            return Ok(Vec::new());
        }
        Ok(self
            .detect_window_regions(window_id, window_bounds)?
            .into_iter()
            .map(|bounds| WindowRegion {
                bounds,
                kind: WindowRegionKind::Pane,
                depth: 0,
                scrollable: None,
            })
            .collect())
    }

    /// Read-only check for automatic scrolling. Legacy backends remain ready.
    fn scroll_target_status(
        &self,
        _window_id: u64,
        _region: ScreenRect,
    ) -> Result<ScrollTargetStatus> {
        Ok(ScrollTargetStatus::Ready)
    }

    fn start_region_session(
        &self,
        _monitor_id: u64,
        _region: ScreenRect,
    ) -> Result<Box<dyn HostRegionCaptureSession>> {
        Err(NianovaError::Platform("当前环境不支持区域连续截图".into()))
    }

    fn scroll_region(
        &self,
        _window_id: u64,
        _region: ScreenRect,
        _wheel_delta: i32,
        _is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<RegionScroll> {
        Ok(RegionScroll::Unavailable)
    }

    fn scroll_wheel_at(&self, _point: ScreenPoint, _wheel_delta: i32) -> Result<()> {
        Err(NianovaError::Platform("当前环境不支持自动滚动".into()))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PlatformScreenCapture;

impl ScreenCaptureBackend for PlatformScreenCapture {
    fn capture_desktop(&self) -> Result<ScreenSnapshot> {
        crate::windows::capture::capture_desktop()
    }

    fn detect_window_regions(
        &self,
        window_id: u64,
        window_bounds: ScreenRect,
    ) -> Result<Vec<ScreenRect>> {
        crate::windows::capture::detect_window_regions(window_id, window_bounds)
    }

    fn probe_window_regions(
        &self,
        window_id: u64,
        window_bounds: ScreenRect,
        point: ScreenPoint,
        stage: WindowRegionStage,
    ) -> Result<Vec<WindowRegion>> {
        crate::windows::capture::probe_window_regions(window_id, window_bounds, point, stage)
    }

    fn scroll_target_status(
        &self,
        window_id: u64,
        region: ScreenRect,
    ) -> Result<ScrollTargetStatus> {
        crate::windows::capture::scroll_target_status(window_id, region)
    }

    fn start_region_session(
        &self,
        monitor_id: u64,
        region: ScreenRect,
    ) -> Result<Box<dyn HostRegionCaptureSession>> {
        crate::windows::capture::start_region_session(monitor_id, region)
    }

    fn scroll_region(
        &self,
        window_id: u64,
        region: ScreenRect,
        wheel_delta: i32,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<RegionScroll> {
        crate::windows::capture::scroll_region(window_id, region, wheel_delta, is_current)
    }

    fn scroll_wheel_at(&self, point: ScreenPoint, wheel_delta: i32) -> Result<()> {
        crate::windows::capture::scroll_wheel_at(point, wheel_delta)
    }
}

/// Returns current physical monitor geometry and pointer position without capturing pixels.
pub fn desktop_monitor_layout() -> Result<(Vec<ScreenMonitor>, ScreenPoint)> {
    crate::windows::capture::desktop_monitor_layout()
}
