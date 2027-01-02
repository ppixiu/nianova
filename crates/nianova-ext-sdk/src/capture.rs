//! Platform-independent frozen desktop capture contract.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{NianovaError, Result};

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
            return Err(NianovaError::InvalidInput(
                "invalid capture rectangle".into(),
            ));
        }
        (self.width as usize)
            .checked_mul(self.height as usize)
            .filter(|count| *count <= MAX_CAPTURE_PIXELS)
            .ok_or_else(|| NianovaError::InvalidInput("capture pixel limit exceeded".into()))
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
            return Err(NianovaError::InvalidInput(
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

/// A visible top-level window rectangle in physical virtual-desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectedWindow {
    /// Opaque window identity for region detection. Zero means unavailable.
    pub id: u64,
    pub bounds: ScreenRect,
}

impl DetectedWindow {
    pub fn new(bounds: ScreenRect) -> Self {
        Self::with_id(0, bounds)
    }

    pub fn with_id(id: u64, bounds: ScreenRect) -> Self {
        Self { id, bounds }
    }
}

/// Frozen frames, pointer position and window bounds from a single desktop capture.
#[derive(Clone)]
pub struct ScreenSnapshot {
    frames: Arc<[ScreenFrame]>,
    cursor: ScreenPoint,
    windows: Arc<[DetectedWindow]>,
}

impl ScreenSnapshot {
    pub fn new(frames: Vec<ScreenFrame>, cursor: ScreenPoint) -> Result<Self> {
        Self::with_windows(frames, cursor, Vec::new())
    }

    /// Creates a snapshot with window bounds supplied in front-to-back desktop Z-order.
    pub fn with_windows(
        frames: Vec<ScreenFrame>,
        cursor: ScreenPoint,
        windows: Vec<DetectedWindow>,
    ) -> Result<Self> {
        if frames.is_empty() {
            return Err(NianovaError::InvalidInput(
                "desktop capture contains no monitors".into(),
            ));
        }
        let mut ids = HashSet::with_capacity(frames.len());
        let mut pixels = 0;
        for frame in &frames {
            if !ids.insert(frame.monitor.id) {
                return Err(NianovaError::InvalidInput(
                    "duplicate capture monitor".into(),
                ));
            }
            pixels += frame.rgba.len() / 4;
            if pixels > MAX_CAPTURE_PIXELS {
                return Err(NianovaError::InvalidInput(
                    "desktop capture pixel limit exceeded".into(),
                ));
            }
        }
        for window in &windows {
            window.bounds.checked_capture_pixels()?;
        }
        Ok(Self {
            frames: frames.into(),
            cursor,
            windows: windows.into(),
        })
    }

    pub fn frames(&self) -> &[ScreenFrame] {
        &self.frames
    }

    pub fn cursor(&self) -> ScreenPoint {
        self.cursor
    }

    /// Returns captured window bounds in front-to-back desktop Z-order.
    pub fn windows(&self) -> &[DetectedWindow] {
        &self.windows
    }
}

/// A packed sRGB RGBA8 frame of a physical desktop region.
#[derive(Clone)]
pub struct CapturedRegionFrame {
    bounds: ScreenRect,
    rgba: Arc<[u8]>,
    captured_at: Instant,
    delivered_at: Instant,
}

impl CapturedRegionFrame {
    pub fn new(bounds: ScreenRect, rgba: impl Into<Arc<[u8]>>) -> Result<Self> {
        let pixels = bounds.checked_capture_pixels()?;
        let rgba = rgba.into();
        if rgba.len() != pixels * 4 {
            return Err(NianovaError::InvalidInput(
                "invalid region frame byte count".into(),
            ));
        }
        let delivered_at = Instant::now();
        Ok(Self {
            bounds,
            rgba,
            captured_at: delivered_at,
            delivered_at,
        })
    }

    pub fn bounds(&self) -> ScreenRect {
        self.bounds
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    pub fn captured_at(&self) -> Instant {
        self.captured_at
    }

    /// Returns when the packed sample became ready for delivery.
    pub fn delivered_at(&self) -> Instant {
        self.delivered_at
    }

    pub fn with_capture_time(mut self, captured_at: Instant) -> Self {
        self.captured_at = captured_at;
        self
    }

    pub fn same_sample(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.rgba, &other.rgba)
    }
}

/// A blocking region capture session, owned by a background worker.
pub trait HostRegionCaptureSession: Send {
    fn grab_frame(&mut self) -> Result<CapturedRegionFrame>;

    /// Wait at most `timeout` for the next delivered sample on a streaming backend.
    /// Legacy backends can keep their blocking grab implementation.
    fn next_frame(&mut self, _timeout: Duration) -> Result<Option<CapturedRegionFrame>> {
        self.grab_frame().map(Some)
    }

    /// Discard pending samples and begin a new delivery epoch. Pausing also stops readback.
    fn reset_stream(&mut self, _streaming: bool) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionScroll {
    Sent(Instant),
    AtEnd,
    OutsideTarget,
    Unavailable,
}

/// Result of checking a bound scroll target without injecting input.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ScrollTargetStatus {
    /// The pointer is inside the bound, unobscured target.
    Ready,
    /// The bound target is unobscured and the foreground window is the target
    /// or a host surface excluded from capture. The token identifies that foreground window.
    /// Outside the selection, only a bounded read of pending motion is permitted.
    Uncovered {
        pointer_inside: bool,
        foreground: u64,
    },
    /// The target is obscured or the pointer is outside without a verified foreground target.
    Outside,
    /// There is no usable bound target for automatic scrolling.
    Unavailable,
}

/// Semantic role of a candidate inside a frozen top-level window.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum WindowRegionKind {
    Document,
    Editor,
    List,
    Pane,
    Control,
}

/// A nested region in physical desktop pixels.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct WindowRegion {
    pub bounds: ScreenRect,
    pub kind: WindowRegionKind,
    /// Nesting depth within the top-level window. Zero means unknown.
    pub depth: u8,
    /// Vertical scroll capability when the provider reports it.
    pub scrollable: Option<bool>,
}

/// Native children can be published before the accessibility provider responds.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum WindowRegionStage {
    Native,
    Accessibility,
}

/// Permission-scoped desktop capture. Native capture may block and should run off the UI thread.
pub trait HostScreenCapture: Send + Sync {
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

    fn scroll_wheel_at(&self, _point: ScreenPoint, _wheel_delta: i32) -> Result<()> {
        Err(NianovaError::Platform("当前环境不支持自动滚动".into()))
    }

    /// Scroll the selected window only. Recheck `is_current` before any native side effect.
    fn scroll_region(
        &self,
        _window_id: u64,
        _region: ScreenRect,
        _wheel_delta: i32,
        _is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<RegionScroll> {
        Ok(RegionScroll::Unavailable)
    }
}

/// Permission-scoped file export to a destination selected by the user.
pub trait HostFileExporter: Send + Sync {
    fn write_export(&self, path: &Path, bytes: &[u8]) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_region_backend_preserves_rectangles_and_target_status_never_scrolls() {
        struct Legacy(ScreenRect);

        impl HostScreenCapture for Legacy {
            fn capture_desktop(&self) -> Result<ScreenSnapshot> {
                panic!("probing should not recapture the desktop");
            }

            fn detect_window_regions(
                &self,
                id: u64,
                bounds: ScreenRect,
            ) -> Result<Vec<ScreenRect>> {
                assert_eq!((id, bounds), (7, self.0));
                Ok(vec![self.0])
            }

            fn scroll_wheel_at(&self, _: ScreenPoint, _: i32) -> Result<()> {
                panic!("readiness queries must not send wheel input");
            }

            fn scroll_region(
                &self,
                _: u64,
                _: ScreenRect,
                _: i32,
                _: Arc<dyn Fn() -> bool + Send + Sync>,
            ) -> Result<RegionScroll> {
                panic!("readiness queries must not perform targeted scrolling");
            }
        }

        let bounds = ScreenRect {
            x: -900,
            y: -80,
            width: 800,
            height: 600,
        };
        let point = ScreenPoint { x: -720, y: 120 };
        let legacy = Legacy(bounds);
        assert_eq!(
            legacy
                .probe_window_regions(7, bounds, point, WindowRegionStage::Native)
                .unwrap(),
            [WindowRegion {
                bounds,
                kind: WindowRegionKind::Pane,
                depth: 0,
                scrollable: None
            }]
        );
        assert!(
            legacy
                .probe_window_regions(8, bounds, point, WindowRegionStage::Accessibility)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            legacy.scroll_target_status(7, bounds).unwrap(),
            ScrollTargetStatus::Ready
        );
    }

    #[test]
    fn detected_window_constructors_preserve_bounds_and_opaque_identity() {
        let bounds = rect(-80, -20, 60, 40);
        assert_eq!(
            DetectedWindow::new(bounds),
            DetectedWindow { id: 0, bounds }
        );
        assert_eq!(
            DetectedWindow::with_id(u64::MAX, bounds),
            DetectedWindow {
                id: u64::MAX,
                bounds
            },
        );
    }

    #[test]
    fn restamping_cached_region_pixels_keeps_sample_identity() {
        let bounds = ScreenRect {
            x: -12,
            y: 5,
            width: 1,
            height: 1,
        };
        let first = CapturedRegionFrame::new(bounds, vec![10, 20, 30, 255]).unwrap();
        let later = first.captured_at() + Duration::from_millis(20);
        let cached = first.clone().with_capture_time(later);
        let fresh = CapturedRegionFrame::new(bounds, first.rgba().to_vec())
            .unwrap()
            .with_capture_time(later);

        assert_eq!(cached.captured_at(), later);
        assert!(first.captured_at() < later);
        assert!(first.same_sample(&cached));
        assert_eq!(first.rgba(), fresh.rgba());
        assert!(!first.same_sample(&fresh));
    }

    #[test]
    fn region_frame_delivery_time_survives_queueing_cloning_and_restamping() {
        let enqueued = Instant::now();
        let original = CapturedRegionFrame::new(rect(-12, 5, 1, 1), vec![1, 2, 3, 255]).unwrap();
        let ready = Instant::now();
        assert_eq!(original.captured_at(), original.delivered_at());
        assert!((enqueued..=ready).contains(&original.delivered_at()));

        let sampled = enqueued - Duration::from_millis(50);
        let delivered = original.clone().with_capture_time(sampled);
        assert_eq!(delivered.captured_at(), sampled);
        assert_eq!(delivered.delivered_at(), original.delivered_at());
        assert!(delivered.delivered_at().duration_since(sampled) >= Duration::from_millis(50));
        assert!(delivered.same_sample(&original));
        assert_eq!(delivered.rgba(), [1, 2, 3, 255]);
    }

    #[test]
    fn screen_capture_defaults_to_no_detected_regions() {
        struct DesktopOnly;
        impl HostScreenCapture for DesktopOnly {
            fn capture_desktop(&self) -> Result<ScreenSnapshot> {
                panic!("the default region probe should not capture the desktop");
            }
        }

        let backend: &dyn HostScreenCapture = &DesktopOnly;
        for id in [0, u64::MAX] {
            assert_eq!(
                backend
                    .detect_window_regions(id, rect(-40, 2, 80, 64))
                    .unwrap(),
                Vec::<ScreenRect>::new(),
            );
        }
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn frame() -> ScreenFrame {
        ScreenFrame::new(
            ScreenMonitor {
                id: 1,
                bounds: rect(-64, -32, 64, 48),
                dpi: 144,
            },
            vec![0; 64 * 48 * 4],
        )
        .unwrap()
    }

    #[test]
    fn region_frame_validates_bounds_and_exact_rgba_length() {
        let bounds = rect(-4, -6, 2, 1);
        let rgba = [1, 2, 3, 255, 4, 5, 6, 128];
        let frame = CapturedRegionFrame::new(bounds, rgba.as_slice()).unwrap();
        assert_eq!(frame.bounds(), bounds);
        assert_eq!(frame.rgba(), rgba);
        for (bounds, len, message) in [
            (rect(0, 0, 0, 1), 0, "invalid capture rectangle"),
            (rect(0, 0, 1, 0), 0, "invalid capture rectangle"),
            (rect(i32::MAX, 0, 1, 1), 4, "invalid capture rectangle"),
            (rect(0, i32::MAX, 1, 1), 4, "invalid capture rectangle"),
            (rect(0, 0, u32::MAX, 1), 0, "invalid capture rectangle"),
            (
                rect(0, 0, MAX_CAPTURE_PIXELS as u32 + 1, 1),
                0,
                "capture pixel limit exceeded",
            ),
            (
                rect(0, 0, MAX_CAPTURE_PIXELS as u32, 1),
                0,
                "invalid region frame byte count",
            ),
            (bounds, 7, "invalid region frame byte count"),
            (bounds, 9, "invalid region frame byte count"),
        ] {
            assert!(
                matches!(CapturedRegionFrame::new(bounds, vec![0; len]), Err(NianovaError::InvalidInput(error)) if error == message),
                "{bounds:?}, {len} bytes"
            );
        }
    }

    #[test]
    fn snapshot_keeps_legacy_constructor_and_window_z_order() {
        let cursor = ScreenPoint { x: -40, y: -20 };
        let frame = frame();
        let legacy = ScreenSnapshot::new(vec![frame.clone()], cursor).unwrap();
        assert!(legacy.windows().is_empty());
        let windows = [
            DetectedWindow::new(rect(-50, -24, 24, 16)),
            DetectedWindow::new(rect(-60, -30, 48, 32)),
        ];
        let snapshot =
            ScreenSnapshot::with_windows(vec![frame.clone()], cursor, windows.to_vec()).unwrap();
        assert_eq!(snapshot.clone().windows(), windows);
        assert_eq!(snapshot.cursor(), cursor);
        assert_eq!(snapshot.frames()[0].monitor(), frame.monitor());
        assert_eq!(snapshot.frames()[0].rgba(), frame.rgba());
        assert!(ScreenSnapshot::with_windows(Vec::new(), cursor, windows.to_vec()).is_err());
        assert!(
            ScreenSnapshot::with_windows(vec![frame.clone(), frame], cursor, windows.to_vec())
                .is_err()
        );
    }

    #[test]
    fn snapshot_rejects_invalid_window_rectangles() {
        let cursor = ScreenPoint { x: -40, y: -20 };
        let invalid = [
            rect(-48, -24, 0, 16),
            rect(-48, -24, 16, 0),
            rect(i32::MAX - 8, 0, 16, 16),
            rect(0, i32::MAX - 8, 16, 16),
            rect(0, 0, 8193, 8192),
        ];
        let rejected = invalid.map(|bounds| {
            matches!(
                ScreenSnapshot::with_windows(
                    vec![frame()],
                    cursor,
                    vec![DetectedWindow::new(bounds)]
                ),
                Err(NianovaError::InvalidInput(_))
            )
        });
        assert_eq!(rejected, [true; 5], "invalid window bounds: {invalid:?}");
    }
}
