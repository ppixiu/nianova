//! System OCR backend abstraction plus pure-Rust image preprocessing and text cleanup helpers.

use nianova_ext_sdk::{
    NianovaError, OcrImage, OcrLanguageInfo, OcrRect, OcrResult, Result, ScreenRect,
};

/// Padding (per side) added in pixels when upscaling small images for OCR.
const SMALL_IMAGE_PAD: u32 = 16;

/// Trait implemented by the operating system's native OCR backend.
pub trait SystemOcrBackend: Send + Sync {
    fn available_languages(&self) -> Vec<OcrLanguageInfo>;
    fn recognize(&self, image: &OcrImage, language: Option<&str>) -> Result<OcrResult>;
}

/// Platform default system OCR backend (Windows WinRT OCR on Windows).
#[derive(Debug, Clone, Copy, Default)]
pub struct PlatformSystemOcr;

impl SystemOcrBackend for PlatformSystemOcr {
    fn available_languages(&self) -> Vec<OcrLanguageInfo> {
        #[cfg(target_os = "windows")]
        return crate::windows::ocr::available_languages();

        #[cfg(not(target_os = "windows"))]
        Vec::new()
    }

    fn recognize(&self, image: &OcrImage, language: Option<&str>) -> Result<OcrResult> {
        #[cfg(target_os = "windows")]
        return crate::windows::ocr::recognize(image, language);

        #[cfg(not(target_os = "windows"))]
        {
            let _ = (image, language);
            Err(NianovaError::Platform("此平台暂不支持系统原生 OCR".into()))
        }
    }
}

/// Image prepared for the OCR engine, along with metadata to map boxes back.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedOcrImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub scale: f32,
    pub pad_x: u32,
    pub pad_y: u32,
    src_width: u32,
    src_height: u32,
}

impl PreparedOcrImage {
    /// Maps a bounding rectangle from prepared-image coordinates back to source image pixels.
    pub fn map_rect_to_source(&self, rect: OcrRect) -> OcrRect {
        let scale = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        let max_x = self.src_width as f32;
        let max_y = self.src_height as f32;
        let pad_x = self.pad_x as f32;
        let pad_y = self.pad_y as f32;

        let rx = finite_or_zero(rect.x);
        let rw = finite_or_zero(rect.width);
        let ry = finite_or_zero(rect.y);
        let rh = finite_or_zero(rect.height);

        let xa = ((rx - pad_x) / scale).clamp(0.0, max_x);
        let xb = ((rx + rw - pad_x) / scale).clamp(0.0, max_x);
        let ya = ((ry - pad_y) / scale).clamp(0.0, max_y);
        let yb = ((ry + rh - pad_y) / scale).clamp(0.0, max_y);

        let left = xa.min(xb);
        let right = xa.max(xb);
        let top = ya.min(yb);
        let bottom = ya.max(yb);

        OcrRect {
            x: left,
            y: top,
            width: (right - left).max(0.0),
            height: (bottom - top).max(0.0),
        }
    }
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

pub(crate) fn validate_ocr_image(image: &OcrImage) -> Result<usize> {
    let pixels = ScreenRect {
        x: 0,
        y: 0,
        width: image.width,
        height: image.height,
    }
    .checked_capture_pixels()?;
    let expected = pixels
        .checked_mul(4)
        .ok_or_else(|| NianovaError::InvalidInput("OCR image byte count overflow".into()))?;
    if image.rgba.len() != expected {
        return Err(NianovaError::InvalidInput(format!(
            "OCR image rgba length {} does not match {}x{} (expected {expected} bytes)",
            image.rgba.len(),
            image.width,
            image.height
        )));
    }
    Ok(pixels)
}

/// Upscales small images (with white padding) and downsamples oversized images so OCR can
/// recognize small text accurately while respecting the engine's maximum image dimension.
pub fn preprocess_ocr_image(image: &OcrImage, max_dimension: u32) -> Result<PreparedOcrImage> {
    if max_dimension == 0 {
        return Err(NianovaError::InvalidInput(
            "max_dimension must be greater than zero".into(),
        ));
    }
    validate_ocr_image(image)?;

    let is_small = image.width < 160 || image.height < 120;
    let is_large = image.width > max_dimension || image.height > max_dimension;

    if is_small {
        let max_pad_total = max_dimension.saturating_sub(SMALL_IMAGE_PAD * 2);
        let avail_w = max_pad_total.max(1) as f32;
        let avail_h = max_pad_total.max(1) as f32;
        let fit_scale = (avail_w / image.width as f32).min(avail_h / image.height as f32);
        let target_scale = 2.0_f32.min(fit_scale).max(f32::EPSILON);

        let scaled_w = ((image.width as f32 * target_scale).round() as u32)
            .max(1)
            .min(max_dimension);
        let scaled_h = ((image.height as f32 * target_scale).round() as u32)
            .max(1)
            .min(max_dimension);

        let pad_x = SMALL_IMAGE_PAD.min(max_dimension.saturating_sub(scaled_w) / 2);
        let pad_y = SMALL_IMAGE_PAD.min(max_dimension.saturating_sub(scaled_h) / 2);

        let scaled_rgba = resize_rgba(&image.rgba, image.width, image.height, scaled_w, scaled_h)?;
        let width = scaled_w + pad_x * 2;
        let height = scaled_h + pad_y * 2;
        let mut rgba = vec![255u8; (width as usize) * (height as usize) * 4];
        let src_stride = scaled_w as usize * 4;
        let dst_stride = width as usize * 4;
        let pad_bytes = pad_x as usize * 4;
        for row in 0..scaled_h as usize {
            let src_start = row * src_stride;
            let dst_start = (row + pad_y as usize) * dst_stride + pad_bytes;
            rgba[dst_start..dst_start + src_stride]
                .copy_from_slice(&scaled_rgba[src_start..src_start + src_stride]);
        }

        return Ok(PreparedOcrImage {
            width,
            height,
            rgba,
            scale: scaled_w as f32 / image.width as f32,
            pad_x,
            pad_y,
            src_width: image.width,
            src_height: image.height,
        });
    }

    if is_large {
        let ratio = (max_dimension as f32 / image.width as f32)
            .min(max_dimension as f32 / image.height as f32);
        let scaled_w = ((image.width as f32 * ratio).round() as u32).clamp(1, max_dimension);
        let scaled_h = ((image.height as f32 * ratio).round() as u32).clamp(1, max_dimension);
        let rgba = resize_rgba(&image.rgba, image.width, image.height, scaled_w, scaled_h)?;
        return Ok(PreparedOcrImage {
            width: scaled_w,
            height: scaled_h,
            rgba,
            scale: scaled_w as f32 / image.width as f32,
            pad_x: 0,
            pad_y: 0,
            src_width: image.width,
            src_height: image.height,
        });
    }

    Ok(PreparedOcrImage {
        width: image.width,
        height: image.height,
        rgba: image.rgba.clone(),
        scale: 1.0,
        pad_x: 0,
        pad_y: 0,
        src_width: image.width,
        src_height: image.height,
    })
}

fn resize_rgba(rgba: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Result<Vec<u8>> {
    if src_w == dst_w && src_h == dst_h {
        return Ok(rgba.to_vec());
    }
    let img = image::RgbaImage::from_raw(src_w, src_h, rgba.to_vec())
        .ok_or_else(|| NianovaError::InvalidInput("invalid RGBA image buffer".into()))?;
    let resized =
        image::imageops::resize(&img, dst_w, dst_h, image::imageops::FilterType::CatmullRom);
    Ok(resized.into_raw())
}

/// Removes spurious half-width spaces inserted between adjacent Chinese tokens by WinRT OCR
/// while keeping a single space between Latin words / numbers.
pub fn clean_winrt_line_words(words: &[&str]) -> String {
    let tokens: Vec<&str> = words
        .iter()
        .map(|token| token.trim())
        .filter(|token| !token.is_empty())
        .collect();

    let mut out = String::new();
    for (idx, token) in tokens.iter().enumerate() {
        if idx > 0 {
            let join_cjk = match (tokens[idx - 1].chars().next_back(), token.chars().next()) {
                (Some(prev), Some(next)) => {
                    (is_cjk_word_char(prev) && is_cjk_word_char(next))
                        || (is_curly_quote(prev)
                            && (is_cjk_char(next)
                                || is_cjk_punctuation(next)
                                || is_curly_quote(next)))
                        || (is_curly_quote(next) && (is_cjk_char(prev) || is_cjk_punctuation(prev)))
                }
                _ => false,
            };
            if !join_cjk {
                out.push(' ');
            }
        }
        out.push_str(token);
    }
    out
}

fn is_cjk_word_char(c: char) -> bool {
    is_cjk_char(c) || is_cjk_punctuation(c)
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x2E80..=0x2FDF
            | 0x3040..=0x30FF
            | 0x31F0..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFF66..=0xFF9F
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEA1
            | 0x2CEB0..=0x2EBEF
            | 0x2F800..=0x2FA1F
            | 0x31350..=0x323AF
    )
}

fn is_curly_quote(c: char) -> bool {
    matches!(c, '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}')
}

fn is_cjk_punctuation(c: char) -> bool {
    matches!(
        c as u32,
        0x3001..=0x303F
            | 0x2014
            | 0x2026
            | 0xFF01..=0xFF0F
            | 0xFF1A..=0xFF20
            | 0xFF3B..=0xFF40
            | 0xFF5B..=0xFF64
            | 0xFFE0..=0xFFE5
    )
}
