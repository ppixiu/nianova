//! Bounded header-only dimension parsing for simple raster image formats.

use std::path::Path;

use nianova_ext_sdk::{HostFileReader, Result};

const MAX_HEADER_SCAN_BYTES: usize = 256 * 1024;
const MAX_SANITY_DIMENSION: u32 = 32_768;

/// Reads `(width, height)` from a simple raster image header via `reader` without decoding pixels.
pub fn read_image_dimensions(
    reader: &dyn HostFileReader,
    path: &Path,
) -> Result<Option<(u32, u32)>> {
    let prefix = reader.read_prefix(path, MAX_HEADER_SCAN_BYTES)?;
    Ok(parse_dimensions_from_bytes(&prefix.bytes))
}

/// Parses `(width, height)` from the leading bytes of PNG, GIF, BMP, WebP, JPEG, or ICO data.
pub fn parse_dimensions_from_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    let dims = parse_png(bytes)
        .or_else(|| parse_gif(bytes))
        .or_else(|| parse_bmp(bytes))
        .or_else(|| parse_webp(bytes))
        .or_else(|| parse_jpeg(bytes))
        .or_else(|| parse_ico(bytes))?;
    if dims.0 == 0 || dims.1 == 0 || dims.0 > MAX_SANITY_DIMENSION || dims.1 > MAX_SANITY_DIMENSION
    {
        return None;
    }
    Some(dims)
}

fn parse_png(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 24 || &b[0..8] != b"\x89PNG\r\n\x1a\n" || &b[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(b[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(b[20..24].try_into().ok()?);
    Some((w, h))
}

fn parse_gif(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 10 || (&b[0..6] != b"GIF87a" && &b[0..6] != b"GIF89a") {
        return None;
    }
    let w = u16::from_le_bytes(b[6..8].try_into().ok()?) as u32;
    let h = u16::from_le_bytes(b[8..10].try_into().ok()?) as u32;
    Some((w, h))
}

fn parse_bmp(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 26 || &b[0..2] != b"BM" {
        return None;
    }
    let dib_size = u32::from_le_bytes(b[14..18].try_into().ok()?);
    if dib_size == 12 {
        // BITMAPCOREHEADER (16-bit unsigned dimensions)
        let w = u16::from_le_bytes(b[18..20].try_into().ok()?) as u32;
        let h = u16::from_le_bytes(b[20..22].try_into().ok()?) as u32;
        Some((w, h))
    } else if dib_size >= 40 {
        // BITMAPINFOHEADER and later (signed 32-bit; height may be negative for top-down BMP)
        let w = i32::from_le_bytes(b[18..22].try_into().ok()?);
        let h = i32::from_le_bytes(b[22..26].try_into().ok()?);
        if w <= 0 || h == 0 {
            return None;
        }
        Some((w as u32, h.unsigned_abs()))
    } else {
        None
    }
}

fn parse_webp(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 30 || &b[0..4] != b"RIFF" || &b[8..12] != b"WEBP" {
        return None;
    }
    match &b[12..16] {
        b"VP8X" => {
            let w = u32::from_le_bytes([b[24], b[25], b[26], 0]) + 1;
            let h = u32::from_le_bytes([b[27], b[28], b[29], 0]) + 1;
            Some((w, h))
        }
        b"VP8L" if b[20] == 0x2F => {
            let bits = u32::from_le_bytes(b[21..25].try_into().ok()?);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h))
        }
        b"VP8 " if b[23] == 0x9D && b[24] == 0x01 && b[25] == 0x2A => {
            let w = (u16::from_le_bytes([b[26], b[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([b[28], b[29]]) & 0x3FFF) as u32;
            Some((w, h))
        }
        _ => None,
    }
}

fn parse_jpeg(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < b.len() {
        while i < b.len() && b[i] != 0xFF {
            i += 1;
        }
        while i < b.len() && b[i] == 0xFF {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let marker = b[i];
        i += 1;

        // Standalone markers without length field
        if marker == 0xD8 || marker == 0xD9 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        // Start of scan ends metadata header region.
        if marker == 0xDA {
            break;
        }
        if i + 1 >= b.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([b[i], b[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > b.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let h = u16::from_be_bytes([b[i + 3], b[i + 4]]) as u32;
            let w = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
            return Some((w, h));
        }
        i += seg_len;
    }
    None
}

fn parse_ico(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([b[0], b[1]]);
    let ico_type = u16::from_le_bytes([b[2], b[3]]);
    let count = u16::from_le_bytes([b[4], b[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return None;
    }
    let mut best: Option<(u32, u32)> = None;
    for idx in 0..count {
        let offset = 6 + idx * 16;
        if offset + 2 > b.len() {
            break;
        }
        let w = if b[offset] == 0 {
            256
        } else {
            b[offset] as u32
        };
        let h = if b[offset + 1] == 0 {
            256
        } else {
            b[offset + 1] as u32
        };
        if best.is_none_or(|(bw, bh)| w * h > bw * bh) {
            best = Some((w, h));
        }
    }
    best
}
