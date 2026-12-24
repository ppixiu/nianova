//! System tray backend wrapping `tray-icon` without a native OS context menu.

use async_channel::Sender;
use nianova_ext_sdk::{NianovaError, Result};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, Rect, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

use crate::types::{PhysRect, TrayEvent, TrayMouseButton};

/// Owns the application's static system tray icon on the event-loop thread.
pub struct TrayBackend {
    tray: TrayIcon,
}

impl TrayBackend {
    /// Creates a tray icon from raw 32-bit RGBA pixel data.
    pub fn from_rgba(tooltip: &str, rgba: Vec<u8>, width: u32, height: u32) -> Result<Self> {
        let icon = Icon::from_rgba(rgba, width, height)
            .map_err(|err| NianovaError::Platform(format!("invalid tray icon RGBA: {err}")))?;
        let tray = TrayIconBuilder::new()
            .with_tooltip(tooltip)
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false)
            .build()
            .map_err(|err| NianovaError::Platform(format!("failed to create tray icon: {err}")))?;
        Ok(Self { tray })
    }

    /// Decodes PNG bytes and creates a tray icon.
    pub fn from_png_bytes(tooltip: &str, png_bytes: &[u8]) -> Result<Self> {
        let decoded = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
            .map_err(|err| {
                NianovaError::InvalidInput(format!("failed to decode tray PNG: {err}"))
            })?;
        let rgba = decoded.into_rgba8();
        let (width, height) = rgba.dimensions();
        Self::from_rgba(tooltip, rgba.into_raw(), width, height)
    }

    /// Updates the hover tooltip for the tray icon.
    pub fn set_tooltip(&self, tooltip: &str) -> Result<()> {
        self.tray
            .set_tooltip(Some(tooltip))
            .map_err(|err| NianovaError::Platform(format!("failed to set tray tooltip: {err}")))
    }

    /// Returns the tray icon rectangle in physical pixels, if reported by the OS.
    pub fn rect(&self) -> Option<PhysRect> {
        self.tray.rect().and_then(convert_rect)
    }

    /// Installs the process-wide tray click forwarder for button-up events.
    ///
    /// `tray-icon` stores this callback in a `OnceLock`, so only the first call takes effect.
    pub fn set_event_handler(tx: Sender<TrayEvent>) {
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                rect,
                button,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let button = match button {
                    MouseButton::Left => TrayMouseButton::Left,
                    MouseButton::Right => TrayMouseButton::Right,
                    MouseButton::Middle => TrayMouseButton::Middle,
                };
                let _ = tx.try_send(TrayEvent::Click {
                    rect: convert_rect(rect),
                    button,
                });
            }
        }));
    }
}

fn convert_rect(rect: Rect) -> Option<PhysRect> {
    if rect.size.width == 0 || rect.size.height == 0 {
        return None;
    }
    Some(PhysRect {
        x: rect.position.x.round() as i32,
        y: rect.position.y.round() as i32,
        w: rect.size.width as i32,
        h: rect.size.height as i32,
    })
}
