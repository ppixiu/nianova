//! Shared thumbnail sizing, pixel conversion, and cross-platform `image` fallback.

use std::io::Cursor;
use std::path::Path;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, ImageReader, Limits, RgbaImage};
use nianova_ext_sdk::{NianovaError, Result};

/// Minimum allowed thumbnail edge length in pixels.
pub(crate) const MIN_THUMBNAIL_PX: u32 = 16;
/// Maximum allowed thumbnail edge length in pixels.
pub(crate) const MAX_THUMBNAIL_PX: u32 = 1024;
/// Maximum image decode allocation budget for fallback thumbnail generation.
const MAX_FALLBACK_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum source image width or height accepted by fallback decoding.
const MAX_FALLBACK_DIM: u32 = 16_384;
/// Maximum source file size accepted by fallback decoding.
const MAX_FALLBACK_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Clamps requested thumbnail edge size into a safe bounded range.
pub(crate) fn clamp_thumbnail_px(size_px: u32) -> u32 {
    size_px.clamp(MIN_THUMBNAIL_PX, MAX_THUMBNAIL_PX)
}

/// Converts a top-down 32bpp BGRA buffer into straight RGBA in place.
///
/// Handles the three common Win32 Shell bitmap alpha conventions:
/// - All-zero alpha channel (legacy opaque GDI bitmap): sets every alpha to `255`.
/// - Premultiplied alpha (PARGB, all channels `<= alpha`): unpremultiplies `0 < a < 255`.
/// - Straight alpha (some channel `> alpha`): swaps B and R without rescaling.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn bgra_to_rgba_in_place(pixels: &mut [u8]) {
    let mut all_alpha_zero = true;
    let mut looks_premultiplied = true;

    for px in pixels.as_chunks::<4>().0 {
        let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
        if a != 0 {
            all_alpha_zero = false;
        }
        if b > a || g > a || r > a {
            looks_premultiplied = false;
        }
    }

    for px in pixels.as_chunks_mut::<4>().0 {
        let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
        if all_alpha_zero {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255;
        } else if looks_premultiplied {
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
                px[3] = 0;
            } else if a == 255 {
                px[0] = r;
                px[1] = g;
                px[2] = b;
                px[3] = 255;
            } else {
                let a32 = u32::from(a);
                let half = a32 / 2;
                px[0] = ((u32::from(r) * 255 + half) / a32).min(255) as u8;
                px[1] = ((u32::from(g) * 255 + half) / a32).min(255) as u8;
                px[2] = ((u32::from(b) * 255 + half) / a32).min(255) as u8;
                px[3] = a;
            }
        } else {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = a;
        }
    }
}

/// Encodes an RGBA8 image buffer as PNG bytes.
pub(crate) fn encode_rgba_png(rgba: &RgbaImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let encoder = PngEncoder::new(Cursor::new(&mut out));
    encoder
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|err| NianovaError::Platform(format!("failed to encode thumbnail PNG: {err}")))?;
    Ok(out)
}

/// Decodes a regular image file with strict memory/dimension limits and encodes a PNG thumbnail.
///
/// Returns `Ok(None)` when `path` is not a regular file, exceeds size limits, or cannot be decoded
/// by the enabled `image` formats.
pub(crate) fn fallback_thumbnail_png(path: &Path, size_px: u32) -> Result<Option<Vec<u8>>> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_FALLBACK_FILE_BYTES {
        return Ok(None);
    }

    let target = clamp_thumbnail_px(size_px);
    let Ok(reader) = ImageReader::open(path) else {
        return Ok(None);
    };
    let Ok(mut reader) = reader.with_guessed_format() else {
        return Ok(None);
    };

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_FALLBACK_DIM);
    limits.max_image_height = Some(MAX_FALLBACK_DIM);
    limits.max_alloc = Some(MAX_FALLBACK_ALLOC_BYTES);
    reader.limits(limits);

    let Ok(img) = reader.decode() else {
        return Ok(None);
    };
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Ok(None);
    }

    let thumb = if w <= target && h <= target {
        img.to_rgba8()
    } else {
        let scale = (f64::from(target) / f64::from(w)).min(f64::from(target) / f64::from(h));
        let tw = ((f64::from(w) * scale).round() as u32).clamp(1, target);
        let th = ((f64::from(h) * scale).round() as u32).clamp(1, target);
        image::imageops::thumbnail(&img, tw, th)
    };

    encode_rgba_png(&thumb).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn bgra_to_rgba_handles_zero_alpha_premultiplied_and_straight() {
        // Legacy opaque bitmap with zero alpha everywhere.
        let mut opaque = vec![10, 20, 30, 0, 40, 50, 60, 0];
        bgra_to_rgba_in_place(&mut opaque);
        assert_eq!(opaque, vec![30, 20, 10, 255, 60, 50, 40, 255]);

        // Premultiplied alpha (50% opaque pure red: r=128, a=128).
        let mut premul = vec![0, 0, 128, 128, 0, 0, 0, 0];
        bgra_to_rgba_in_place(&mut premul);
        assert_eq!(premul[0], 255);
        assert_eq!(premul[1], 0);
        assert_eq!(premul[2], 0);
        assert_eq!(premul[3], 128);
        assert_eq!(&premul[4..8], &[0, 0, 0, 0]);

        // Straight alpha (r=200 > a=100).
        let mut straight = vec![20, 40, 200, 100];
        bgra_to_rgba_in_place(&mut straight);
        assert_eq!(straight, vec![200, 40, 20, 100]);
    }

    #[test]
    fn fallback_thumbnail_resizes_png_and_skips_missing_or_invalid_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("wide.png");
        let img = RgbaImage::from_pixel(200, 100, Rgba([20, 140, 180, 255]));
        img.save(&src).unwrap();

        let bytes = fallback_thumbnail_png(&src, 64)
            .unwrap()
            .expect("expected thumbnail PNG");
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!(decoded.width(), 64);
        assert_eq!(decoded.height(), 32);

        // Missing path and directory return Ok(None).
        assert!(
            fallback_thumbnail_png(&dir.path().join("missing.png"), 64)
                .unwrap()
                .is_none()
        );
        assert!(fallback_thumbnail_png(dir.path(), 64).unwrap().is_none());

        // Corrupt bytes return Ok(None).
        let bad = dir.path().join("bad.png");
        std::fs::write(&bad, b"not a real png").unwrap();
        assert!(fallback_thumbnail_png(&bad, 64).unwrap().is_none());
    }
}
