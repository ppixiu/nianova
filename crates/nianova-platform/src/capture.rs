//! Frozen monitor capture for the current platform.

use nianova_ext_sdk::{Result, ScreenMonitor, ScreenPoint, ScreenSnapshot};

/// A blocking one-shot snapshot of the physical desktop as sRGB RGBA8 frames.
pub trait ScreenCaptureBackend: Send + Sync {
    fn capture_desktop(&self) -> Result<ScreenSnapshot>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PlatformScreenCapture;

impl ScreenCaptureBackend for PlatformScreenCapture {
    fn capture_desktop(&self) -> Result<ScreenSnapshot> {
        #[cfg(target_os = "windows")]
        return crate::windows::capture::capture_desktop();

        #[cfg(not(target_os = "windows"))]
        Err(unavailable())
    }
}

/// Returns current physical monitor geometry and pointer position without capturing pixels.
pub fn desktop_monitor_layout() -> Result<(Vec<ScreenMonitor>, ScreenPoint)> {
    #[cfg(target_os = "windows")]
    return crate::windows::capture::desktop_monitor_layout();

    #[cfg(not(target_os = "windows"))]
    Err(unavailable())
}

#[cfg(not(target_os = "windows"))]
fn unavailable() -> nianova_ext_sdk::NianovaError {
    nianova_ext_sdk::NianovaError::Platform("此平台暂不支持屏幕截图".into())
}
