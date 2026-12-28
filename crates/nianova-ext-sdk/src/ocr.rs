//! Pure value-type contracts for OCR (optical character recognition) services.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::capture::ScreenRect;
use crate::error::{NianovaError, Result};

/// Built-in system (WinRT on Windows) OCR engine identifier.
pub const OCR_ENGINE_SYSTEM: &str = "system";
/// Local PP-OCRv6 tiny model identifier.
pub const OCR_ENGINE_PPOCR_V6_TINY: &str = "ppocr-v6-tiny";
/// Local PP-OCRv6 small model identifier.
pub const OCR_ENGINE_PPOCR_V6_SMALL: &str = "ppocr-v6-small";
/// Automatic language detection / system profile language tag.
pub const OCR_LANGUAGE_AUTO: &str = "auto";

/// Packed RGBA8 image to recognize, in top-to-bottom row-major order.
#[derive(Clone, PartialEq)]
pub struct OcrImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl OcrImage {
    /// Validates non-zero dimensions, pixel-count bounds, and exact RGBA byte length.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self> {
        let pixels = ScreenRect {
            x: 0,
            y: 0,
            width,
            height,
        }
        .checked_capture_pixels()?;
        let expected_bytes = pixels
            .checked_mul(4)
            .ok_or_else(|| NianovaError::InvalidInput("OCR image byte count overflow".into()))?;
        if rgba.len() != expected_bytes {
            return Err(NianovaError::InvalidInput(format!(
                "OCR image rgba length {} does not match {width}x{height} (expected {expected_bytes} bytes)",
                rgba.len()
            )));
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }
}

impl fmt::Debug for OcrImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("rgba_len", &self.rgba.len())
            .finish()
    }
}

/// An OCR language / recognizer locale entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrLanguageInfo {
    pub tag: String,
    pub display_name: String,
}

/// Runtime availability and download state of an OCR engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OcrEngineStatus {
    Ready,
    MissingModel {
        required_bytes: u64,
    },
    Downloading {
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    Unavailable {
        reason: String,
    },
}

/// Metadata and current state of an OCR engine exposed to extensions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrEngineInfo {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub requires_model: bool,
    pub installed_bytes: Option<u64>,
    pub status: OcrEngineStatus,
    pub languages: Vec<OcrLanguageInfo>,
}

/// Rectangle in source image physical pixels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// One recognized word with its bounding box in source image coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrWord {
    pub text: String,
    pub bounds: OcrRect,
}

/// One recognized line of text and its words.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrLine {
    pub text: String,
    pub bounds: OcrRect,
    pub words: Vec<OcrWord>,
}

/// Full OCR output for one image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OcrResult {
    pub engine_id: String,
    pub language: Option<String>,
    pub text: String,
    pub lines: Vec<OcrLine>,
    pub elapsed_ms: u64,
}

/// Request to recognize text from an in-memory image.
#[derive(Clone, PartialEq)]
pub struct OcrRequest {
    pub image: OcrImage,
    pub engine_id: Option<String>,
    pub language: Option<String>,
}

impl fmt::Debug for OcrRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrRequest")
            .field("image", &self.image)
            .field("engine_id", &self.engine_id)
            .field("language", &self.language)
            .finish()
    }
}

/// RAII subscription handle that unsubscribes a status listener when dropped.
pub struct OcrStatusSubscription {
    cancel: Option<Box<dyn FnOnce() + Send>>,
}

impl OcrStatusSubscription {
    /// Creates a subscription that invokes `cancel` once when dropped.
    pub fn new(cancel: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
        }
    }

    /// Creates a no-op subscription that does nothing on drop.
    pub fn noop() -> Self {
        Self { cancel: None }
    }
}

impl fmt::Debug for OcrStatusSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrStatusSubscription")
            .field("active", &self.cancel.is_some())
            .finish()
    }
}

impl Drop for OcrStatusSubscription {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

/// Host-controlled OCR service exposed to extensions.
pub trait HostOcr: Send + Sync {
    fn list_engines(&self) -> Vec<OcrEngineInfo>;
    fn recognize(&self, request: OcrRequest) -> Result<OcrResult>;
    fn start_model_download(&self, engine_id: &str) -> Result<()>;
    fn cancel_model_download(&self, engine_id: &str) -> Result<()>;
    fn delete_model(&self, engine_id: &str) -> Result<()>;
    fn subscribe_status(
        &self,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<OcrStatusSubscription>;
}
