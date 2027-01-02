//! Converts the Windows compositor's linear scRGB pixels to a standard SDR image.

use half::f16;
use nianova_ext_sdk::{NianovaError, Result, ScreenRect};
use rayon::prelude::*;
use std::sync::OnceLock;

const HDR_KNEE: f32 = 0.75;
const HDR_THRESHOLD: f32 = 1.001;
const COLOR_TILE_PIXELS: usize = 32 * 1024;
const CHANNEL_TABLE_LEN: usize = 1 << 16;
const POSITIVE_FINITE_END: usize = 0x7c00;
const EXACT_CONVERSION: u16 = u16::MAX;
const RGB_BITS: u64 = 0x0000_ffff_ffff_ffff;

fn linear_table() -> &'static [f32] {
    static LINEAR: OnceLock<Box<[f32]>> = OnceLock::new();
    LINEAR.get_or_init(|| {
        (0..CHANNEL_TABLE_LEN)
            .map(|bits| {
                let value = f16::from_bits(bits as u16).to_f32();
                if value.is_finite() { value } else { 0.0 }
            })
            .collect()
    })
}

fn channel_bits(rgb: u64) -> [usize; 3] {
    [
        rgb as u16 as usize,
        (rgb >> 16) as u16 as usize,
        (rgb >> 32) as u16 as usize,
    ]
}

fn linear_rgb([r, g, b]: [usize; 3], inverse_white: f32, linear: &[f32]) -> [f32; 3] {
    [
        linear[r] * inverse_white,
        linear[g] * inverse_white,
        linear[b] * inverse_white,
    ]
}

fn luminance([r, g, b]: [f32; 3]) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn encode_srgb(linear: f32) -> u8 {
    let encoded = if linear <= 0.003_130_8 {
        12.92 * linear
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

fn srgb_table() -> &'static [u8] {
    static SRGB: OnceLock<Box<[u8]>> = OnceLock::new();
    SRGB.get_or_init(|| {
        (0..CHANNEL_TABLE_LEN)
            .map(|index| encode_srgb(index as f32 / (CHANNEL_TABLE_LEN - 1) as f32))
            .collect()
    })
}

fn srgb_byte(linear: f32, table: &[u8]) -> u8 {
    let linear = linear.clamp(0.0, 1.0);
    let index = (linear * (CHANNEL_TABLE_LEN - 1) as f32) as usize;
    let code = table[index];
    // At a quantization boundary use the original transfer function.
    if table.get(index + 1).is_some_and(|&next| next != code) {
        encode_srgb(linear)
    } else {
        code
    }
}

fn sdr_channel_table(inverse_white: f32, linear: &[f32], srgb: &[u8]) -> Box<[u16]> {
    linear
        .iter()
        .map(|&channel| channel * inverse_white)
        .map(|channel| {
            // The in-gamut tone path is the identity, with rounding in the
            // subtraction and addition of luminance. If that rounding could
            // change the encoded byte, keep the full per-pixel calculation.
            let margin = 2.0 * f32::EPSILON;
            let low = ((channel - margin).max(0.0) * (CHANNEL_TABLE_LEN - 1) as f32) as usize;
            let high = (((channel + margin).min(1.0) * (CHANNEL_TABLE_LEN - 1) as f32).ceil()
                as usize)
                .min(CHANNEL_TABLE_LEN - 1);
            if srgb[low] == srgb[high] {
                u16::from(srgb[low])
            } else {
                EXACT_CONVERSION
            }
        })
        .collect()
}

fn direct_srgb([r, g, b]: [usize; 3], table: &[u16]) -> Option<[u8; 4]> {
    let r = *table.get(r)?;
    let g = *table.get(g)?;
    let b = *table.get(b)?;
    if r == EXACT_CONVERSION || g == EXACT_CONVERSION || b == EXACT_CONVERSION {
        return None;
    }
    Some([r as u8, g as u8, b as u8, 255])
}

struct ToneCurve {
    peak: f32,
    scaled_peak_squared: f32,
}

impl ToneCurve {
    fn map(&self, y: f32) -> f32 {
        if self.peak <= HDR_THRESHOLD || y <= HDR_KNEE {
            return y.min(1.0);
        }
        // Apply extended Reinhard only above the knee so SDR midtones stay stable.
        let range = 1.0 - HDR_KNEE;
        let z = (y - HDR_KNEE) / range;
        (HDR_KNEE + range * z * (1.0 + z / self.scaled_peak_squared) / (1.0 + z)).min(1.0)
    }
}

fn map_srgb(rgb: [f32; 3], curve: &ToneCurve, srgb: &[u8]) -> [u8; 4] {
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
    let [r, g, b] = offset.map(|delta| srgb_byte(mapped + chroma * delta, srgb));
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
        return Err(NianovaError::InvalidInput(
            "invalid scRGB frame layout or white level".into(),
        ));
    }
    let inverse_white = 1000.0 / sdr_white_level as f32;
    let linear = linear_table();
    let srgb = srgb_table();
    let sdr_end =
        linear[..POSITIVE_FINITE_END].partition_point(|&value| value * inverse_white <= 1.0);
    let custom;
    let direct: &[u16] = if pixels < COLOR_TILE_PIXELS {
        &[]
    } else if sdr_white_level == 1000 {
        static REFERENCE: OnceLock<Box<[u16]>> = OnceLock::new();
        REFERENCE.get_or_init(|| sdr_channel_table(inverse_white, &linear[..sdr_end], srgb))
    } else {
        custom = sdr_channel_table(inverse_white, &linear[..sdr_end], srgb);
        &custom
    };
    let rows_per_tile = (COLOR_TILE_PIXELS / width as usize).max(1);
    let tile_rows = |tile: usize| {
        let first = tile * rows_per_tile;
        (first..(first + rows_per_tile).min(height as usize))
            .map(|row| bytes[row * row_pitch..][..row_bytes].as_chunks::<8>().0)
    };
    let tile_count = (height as usize).div_ceil(rows_per_tile);
    let tile_peak = |tile| {
        let mut peak = 0.0_f32;
        let mut previous = RGB_BITS + 1;
        for row in tile_rows(tile) {
            for pixel in row {
                let rgb = u64::from_le_bytes(*pixel) & RGB_BITS;
                if rgb != previous {
                    previous = rgb;
                    let [r, g, b] = channel_bits(rgb);
                    // SDR pixels cannot activate the HDR curve or raise an HDR peak.
                    if r >= sdr_end || g >= sdr_end || b >= sdr_end {
                        peak = peak.max(luminance(linear_rgb([r, g, b], inverse_white, linear)));
                    }
                }
            }
        }
        peak
    };
    let peak = if tile_count > 1 {
        (0..tile_count)
            .into_par_iter()
            .map(tile_peak)
            .reduce(|| 0.0, f32::max)
    } else {
        tile_peak(0)
    };
    let curve = ToneCurve {
        peak,
        scaled_peak_squared: ((peak - HDR_KNEE) / (1.0 - HDR_KNEE)).powi(2),
    };
    let direct = if peak > HDR_THRESHOLD {
        // Below the knee the global HDR shoulder does not affect these colors.
        let below_knee =
            linear[..direct.len()].partition_point(|&value| value * inverse_white <= HDR_KNEE);
        &direct[..below_knee]
    } else {
        direct
    };
    let mut rgba = vec![0; pixels * 4];
    let convert = |tile, output: &mut [u8]| {
        let mut previous = RGB_BITS + 1;
        let mut encoded = [0; 4];
        for (out_row, in_row) in output.chunks_exact_mut(row_bytes / 2).zip(tile_rows(tile)) {
            for (out, pixel) in out_row.as_chunks_mut::<4>().0.iter_mut().zip(in_row) {
                let rgb = u64::from_le_bytes(*pixel) & RGB_BITS;
                if rgb != previous {
                    previous = rgb;
                    let bits = channel_bits(rgb);
                    encoded = direct_srgb(bits, direct).unwrap_or_else(|| {
                        map_srgb(linear_rgb(bits, inverse_white, linear), &curve, srgb)
                    });
                }
                *out = encoded;
            }
        }
    };
    if tile_count > 1 {
        rgba.par_chunks_mut(rows_per_tile * width as usize * 4)
            .enumerate()
            .for_each(|(tile, output)| convert(tile, output));
    } else {
        convert(0, &mut rgba);
    }
    Ok(rgba)
}

pub(super) fn bgra8_to_rgba8(bytes: &mut [u8]) {
    if bytes.len() >= COLOR_TILE_PIXELS * 8 {
        bytes
            .par_chunks_mut(COLOR_TILE_PIXELS * 4)
            .for_each(swap_bgra);
    } else {
        swap_bgra(bytes);
    }
}

fn swap_bgra(bytes: &mut [u8]) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let bytes = if std::arch::is_x86_feature_detected!("ssse3") {
        // SAFETY: SSSE3 was checked at runtime and the function only uses complete blocks.
        unsafe { swap_bgra_ssse3(bytes) }
    } else {
        bytes
    };
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn swap_bgra_ssse3(bytes: &mut [u8]) -> &mut [u8] {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let order = _mm_setr_epi8(2, 1, 0, -1, 6, 5, 4, -1, 10, 9, 8, -1, 14, 13, 12, -1);
    let alpha = _mm_set1_epi32(0xff00_0000_u32 as i32);
    let (blocks, tail) = bytes.as_chunks_mut::<16>();
    for block in blocks {
        let address = block.as_mut_ptr().cast::<__m128i>();
        // SAFETY: Each exclusive block contains all 16 bytes. The instructions allow unaligned data.
        unsafe {
            let bgra = _mm_loadu_si128(address);
            _mm_storeu_si128(address, _mm_or_si128(_mm_shuffle_epi8(bgra, order), alpha));
        }
    }
    tail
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

    #[test]
    fn sdr_conversion_preserves_guards_at_simd_and_parallel_boundaries() {
        let tile = COLOR_TILE_PIXELS * 4;
        for len in [
            0,
            3,
            4,
            12,
            15,
            16,
            17,
            20,
            31,
            32,
            33,
            tile * 2 - 1,
            tile * 2,
            tile * 2 + 23,
        ] {
            let mut storage: Vec<u8> = (0..len + 7)
                .map(|i| ((i * 17 + i / 16 * 29) % 251) as u8)
                .collect();
            let mut expected = storage.clone();
            for pixel in expected[3..3 + len].as_chunks_mut::<4>().0 {
                let [b, g, r, _] = *pixel;
                *pixel = [r, g, b, 255];
            }
            bgra8_to_rgba8(&mut storage[3..3 + len]);
            assert_eq!(storage, expected, "unaligned input of {len} bytes");
        }
    }

    #[test]
    fn fp16_fast_conversion_matches_full_tone_mapping_with_repeated_colors() {
        let width = 513usize;
        let height = 257usize;
        let pitch = width * 8 + 13;
        for white in [1000, 1733, 4000] {
            let inverse_white = 1000.0 / white as f32;
            let linear = linear_table();
            let srgb = srgb_table();
            let last_sdr = linear[..POSITIVE_FINITE_END]
                .partition_point(|value| value * inverse_white <= 1.0)
                - 1;
            for hdr in [false, true] {
                let mut input = vec![0xff; height * pitch];
                let mut colors = Vec::with_capacity(width * height);
                for (row, bytes) in input.chunks_exact_mut(pitch).enumerate() {
                    for (column, pixel) in bytes[..width * 8]
                        .as_chunks_mut::<8>()
                        .0
                        .iter_mut()
                        .enumerate()
                    {
                        // RGB repeats across a row boundary while alpha changes.
                        let sample = (row * width + column) / 3;
                        let rgb = if hdr && sample.is_multiple_of(13) {
                            [0x5400, 0xb800, 0x7e00]
                        } else {
                            [sample, sample * 17, sample * 31].map(|idx| idx % (last_sdr + 1))
                        };
                        colors.push(linear_rgb(rgb, inverse_white, linear));
                        for (channel, bits) in pixel.as_chunks_mut::<2>().0.iter_mut().zip([
                            rgb[0] as u16,
                            rgb[1] as u16,
                            rgb[2] as u16,
                            column as u16,
                        ]) {
                            *channel = bits.to_le_bytes();
                        }
                    }
                }

                let peak = colors.iter().copied().map(luminance).fold(0.0, f32::max);
                assert_eq!(peak > HDR_THRESHOLD, hdr);
                let curve = ToneCurve {
                    peak,
                    scaled_peak_squared: ((peak - HDR_KNEE) / (1.0 - HDR_KNEE)).powi(2),
                };
                let rgba =
                    scrgb_fp16_to_srgb8(&input, width as u32, height as u32, pitch, white).unwrap();
                assert_eq!(rgba.len(), width * height * 4);
                for (pixel, (actual, rgb)) in rgba.as_chunks::<4>().0.iter().zip(colors).enumerate()
                {
                    assert_eq!(
                        *actual,
                        map_srgb(rgb, &curve, srgb),
                        "white={white}, HDR={hdr}, pixel={pixel}, RGB={rgb:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn fp16_large_padded_selection_matches_serial_tiles_with_a_global_peak() {
        let (width, height) = (1801u32, 1100u32);
        let row_bytes = width as usize * 8;
        let pitch = row_bytes + 37;
        let mut bytes = vec![0xff; pitch * (height as usize - 1) + row_bytes];
        let samples = fp16_row(&[
            [0.36, 0.36, 0.36, 0.0],
            [2.0, 2.0, 2.0, 1.0],
            [2.2, -0.6, 0.4, 1.0],
            [f32::NAN, f32::INFINITY, 0.0, 1.0],
        ]);
        for (y, row) in bytes.chunks_mut(pitch).enumerate() {
            for (x, pixel) in row[..row_bytes]
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .enumerate()
            {
                let sample = (x + y) % 4 * 8;
                pixel.copy_from_slice(&samples[sample..sample + 8]);
            }
        }
        let peak = fp16_row(&[[16.0, 16.0, 16.0, 1.0]]);
        bytes[pitch * (height as usize - 1) + row_bytes - 8..].copy_from_slice(&peak);
        let expected_with_peak = |row: &[u8]| {
            let mut input = row.to_vec();
            input.extend_from_slice(&peak);
            let mut output = scrgb_fp16_to_srgb8(&input, width + 1, 1, input.len(), 2000).unwrap();
            output.truncate(width as usize * 4);
            output
        };
        let convert = || scrgb_fp16_to_srgb8(&bytes, width, height, pitch, 2000).unwrap();
        let pool = |threads| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
        };
        let serial = pool(1).install(convert);
        let parallel = pool(4).install(convert);
        assert_eq!(parallel.len(), width as usize * height as usize * 4);
        assert_eq!(parallel, serial);
        for (y, (output, row)) in parallel
            .chunks_exact(width as usize * 4)
            .zip(bytes.chunks(pitch))
            .enumerate()
        {
            assert_eq!(output, expected_with_peak(&row[..row_bytes]), "row {y}");
        }
        assert_pixel_near(&parallel[..4], [118, 118, 118, 255]);
        assert_pixel_near(&parallel[4..8], [240, 240, 240, 255]);
        assert_eq!(&parallel[parallel.len() - 4..], &[255; 4]);
    }
}
