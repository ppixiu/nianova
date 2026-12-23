//! Converts the Windows compositor's linear scRGB pixels to a standard SDR image.

use half::f16;
use nianlai_ext_sdk::{NianlaiError, Result, ScreenRect};

const HDR_KNEE: f32 = 0.75;
const HDR_THRESHOLD: f32 = 1.001;

fn linear_rgb(pixel: &[u8; 8], inverse_white: f32) -> [f32; 3] {
    [0, 2, 4].map(|offset| {
        let channel = f16::from_le_bytes([pixel[offset], pixel[offset + 1]]).to_f32();
        if channel.is_finite() {
            channel * inverse_white
        } else {
            0.0
        }
    })
}

fn luminance([r, g, b]: [f32; 3]) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn srgb_byte(linear: f32) -> u8 {
    let linear = linear.clamp(0.0, 1.0);
    let encoded = if linear <= 0.003_130_8 {
        12.92 * linear
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

struct ToneCurve {
    peak: f32,
    scaled_peak: f32,
}

impl ToneCurve {
    fn map(&self, y: f32) -> f32 {
        if self.peak <= HDR_THRESHOLD || y <= HDR_KNEE {
            return y.min(1.0);
        }
        // Apply extended Reinhard only above the knee so SDR midtones stay stable.
        let range = 1.0 - HDR_KNEE;
        let z = (y - HDR_KNEE) / range;
        (HDR_KNEE + range * z * (1.0 + z / self.scaled_peak.powi(2)) / (1.0 + z)).min(1.0)
    }
}

fn map_srgb(rgb: [f32; 3], curve: &ToneCurve) -> [u8; 4] {
    let y = luminance(rgb);
    if y <= 0.0 {
        return [0, 0, 0, 255];
    }
    let mapped = curve.map(y);
    let scale = mapped / y;
    let offset = rgb.map(|channel| channel * scale - mapped);
    // Reduce chroma toward a neutral of the same luminance. Channel clipping
    // would distort both hue and luminance in wide-gamut content.
    let chroma = offset.iter().fold(1.0_f32, |factor, &channel| {
        if channel > 0.0 {
            factor.min((1.0 - mapped) / channel)
        } else if channel < 0.0 {
            factor.min(-mapped / channel)
        } else {
            factor
        }
    });
    let [r, g, b] = offset.map(|delta| srgb_byte(mapped + chroma * delta));
    [r, g, b, 255]
}

pub(super) fn scrgb_fp16_to_srgb8(
    bytes: &[u8],
    width: u32,
    height: u32,
    row_pitch: usize,
    sdr_white_level: u32,
) -> Result<Vec<u8>> {
    let pixels = ScreenRect {
        x: 0,
        y: 0,
        width,
        height,
    }
    .checked_capture_pixels()?;
    let row_bytes = width as usize * 8;
    let required = row_pitch
        .checked_mul(height as usize - 1)
        .and_then(|offset| offset.checked_add(row_bytes));
    if sdr_white_level == 0 || row_pitch < row_bytes || required.is_none_or(|n| n > bytes.len()) {
        return Err(NianlaiError::InvalidInput(
            "invalid scRGB frame layout or white level".into(),
        ));
    }
    let inverse_white = 1000.0 / sdr_white_level as f32;
    let colors = || {
        (0..height as usize)
            .flat_map(|row| {
                bytes[row * row_pitch..row * row_pitch + row_bytes]
                    .as_chunks::<8>()
                    .0
                    .iter()
            })
            .map(|pixel| linear_rgb(pixel, inverse_white))
    };
    let peak = colors().map(luminance).fold(0.0, f32::max);
    let curve = ToneCurve {
        peak,
        scaled_peak: (peak - HDR_KNEE) / (1.0 - HDR_KNEE),
    };
    let mut rgba = Vec::with_capacity(pixels * 4);
    for rgb in colors() {
        rgba.extend_from_slice(&map_srgb(rgb, &curve));
    }
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;
    use half::f16;

    fn fp16_row(pixels: &[[f32; 4]]) -> Vec<u8> {
        pixels
            .iter()
            .flatten()
            .flat_map(|value| f16::from_f32(*value).to_le_bytes())
            .collect()
    }

    fn assert_pixel_near(actual: &[u8], expected: [u8; 4]) {
        assert!(
            actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 1),
            "expected {expected:?}; actual {actual:?}"
        );
    }

    #[test]
    fn capture_color_normalizes_sdr_white() {
        for white in [1000, 2000] {
            let reference = white as f32 / 1000.0;
            let bytes = fp16_row(&[
                [0.0, 0.0, 0.0, 1.0],
                [reference * 0.18; 4],
                [reference; 4],
                [reference, 0.0, 0.0, 1.0],
                [0.0, reference, 0.0, 1.0],
                [0.0, 0.0, reference, 1.0],
            ]);
            let result = scrgb_fp16_to_srgb8(&bytes, 6, 1, bytes.len(), white).unwrap();
            for (pixel, expected) in result.as_chunks::<4>().0.iter().zip([
                [0, 0, 0, 255],
                [118, 118, 118, 255],
                [255; 4],
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
            ]) {
                assert_pixel_near(pixel, expected);
            }
        }
    }

    #[test]
    fn capture_color_keeps_distinct_hdr_highlights() {
        let input = [0.0, 0.36, 1.0, 2.0, 4.0, 8.0, 16.0];
        let pixels = input.map(|value| [value, value, value, 1.0]);
        let bytes = fp16_row(&pixels);
        let result = scrgb_fp16_to_srgb8(&bytes, 7, 1, bytes.len(), 2000).unwrap();
        for (pixel, expected) in result
            .as_chunks::<4>()
            .0
            .iter()
            .zip([0, 118, 188, 240, 250, 253, 255])
        {
            assert_pixel_near(pixel, [expected, expected, expected, 255]);
            assert_eq!(pixel[0..2], pixel[1..3]);
        }
        assert!(
            result[12..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[0])
                .is_sorted_by(|a, b| a < b)
        );
    }

    #[test]
    fn capture_color_handles_extended_gamut_and_pitch() {
        let mut bytes = fp16_row(&[[1.1, -0.3, 0.2, 1.0], [0.18, 0.18, 0.18, 0.0]]);
        bytes.extend([255; 8]);
        bytes.extend(fp16_row(&[
            [f32::INFINITY, f32::NAN, 0.0, 1.0],
            [0.0, 0.0, 0.0, 1.0],
        ]));
        let rgba = scrgb_fp16_to_srgb8(&bytes, 2, 2, 24, 1000).unwrap();
        assert!(rgba[0] > rgba[2] && rgba[2] > rgba[1]);
        assert_pixel_near(&rgba[4..8], [118, 118, 118, 255]);
        assert_eq!(&rgba[8..], &[0, 0, 0, 255, 0, 0, 0, 255]);
        assert!(scrgb_fp16_to_srgb8(&bytes, 2, 2, 15, 1000).is_err());
        assert!(scrgb_fp16_to_srgb8(&bytes[..16], 2, 2, 24, 1000).is_err());
        assert!(scrgb_fp16_to_srgb8(&bytes, 2, 2, 24, 0).is_err());
    }
}
