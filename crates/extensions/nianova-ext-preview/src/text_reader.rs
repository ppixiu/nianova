//! Bounded, encoding-safe prefix and chunked streaming text readers for file previews.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nianova_ext_sdk::{ChunkedTextSource, HostFileReader, Result, TextChunk};

const ENCODING_SAMPLE_BYTES: usize = 4096;

/// Detected text encoding for chunked streaming reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

impl TextEncoding {
    /// Byte length of the leading BOM header to skip at offset 0.
    pub fn bom_len(self) -> u64 {
        match self {
            Self::Utf8 => 0,
            Self::Utf8Bom => 3,
            Self::Utf16Le | Self::Utf16Be => 2,
        }
    }
}

/// Decoded bounded text snapshot from a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextReadOutcome {
    Text { text: String, truncated: bool },
    Binary,
}

/// Reads at most `max_bytes` of readable text from `path` via `reader`, detecting UTF-8/UTF-16
/// BOMs and rejecting binary files containing NUL bytes.
pub fn read_text_prefix(
    reader: &dyn HostFileReader,
    path: &Path,
    max_bytes: usize,
) -> Result<TextReadOutcome> {
    let prefix = reader.read_prefix(path, max_bytes)?;
    Ok(decode_text_bytes(&prefix.bytes, prefix.truncated))
}

fn decode_text_bytes(bytes: &[u8], truncated: bool) -> TextReadOutcome {
    if bytes.is_empty() {
        return TextReadOutcome::Text {
            text: String::new(),
            truncated: false,
        };
    }

    // UTF-16LE BOM
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16_prefix(rest, false, truncated);
    }
    // UTF-16BE BOM
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16_prefix(rest, true, truncated);
    }

    // UTF-8 BOM (strip silently)
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if body.contains(&0) {
        return TextReadOutcome::Binary;
    }

    match std::str::from_utf8(body) {
        Ok(s) => TextReadOutcome::Text {
            text: s.to_owned(),
            truncated,
        },
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            // When truncated at `max_bytes`, allow an incomplete trailing UTF-8 sequence.
            if truncated && err.error_len().is_none() {
                let s = std::str::from_utf8(&body[..valid_up_to]).expect("valid utf-8 prefix");
                TextReadOutcome::Text {
                    text: s.to_owned(),
                    truncated: true,
                }
            } else {
                TextReadOutcome::Binary
            }
        }
    }
}

fn decode_utf16_prefix(bytes: &[u8], big_endian: bool, truncated: bool) -> TextReadOutcome {
    let even_len = bytes.len() - (bytes.len() % 2);
    if !truncated && !bytes.len().is_multiple_of(2) {
        return TextReadOutcome::Binary;
    }
    let units = bytes[..even_len].as_chunks::<2>().0.iter().map(|pair| {
        if big_endian {
            u16::from_be_bytes(*pair)
        } else {
            u16::from_le_bytes(*pair)
        }
    });
    let text: String = std::char::decode_utf16(units)
        .map(|r| r.unwrap_or(std::char::REPLACEMENT_CHARACTER))
        .collect();
    TextReadOutcome::Text { text, truncated }
}

fn detect_encoding(bytes: &[u8], eof: bool) -> Option<TextEncoding> {
    if bytes.is_empty() {
        return None;
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if eof && !rest.len().is_multiple_of(2) {
            return None;
        }
        return Some(TextEncoding::Utf16Le);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        if eof && !rest.len().is_multiple_of(2) {
            return None;
        }
        return Some(TextEncoding::Utf16Be);
    }

    let (encoding, body) = if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        (TextEncoding::Utf8Bom, rest)
    } else {
        (TextEncoding::Utf8, bytes)
    };
    if body.contains(&0) {
        return None;
    }
    match std::str::from_utf8(body) {
        Ok(_) => Some(encoding),
        Err(err) if !eof && err.error_len().is_none() => Some(encoding),
        Err(_) => None,
    }
}

/// On-demand chunked text source backed by [`HostFileReader::read_chunk`].
pub struct StreamedTextSource {
    reader: Arc<dyn HostFileReader>,
    path: PathBuf,
    total_size: u64,
    encoding: TextEncoding,
    language: Option<String>,
}

impl StreamedTextSource {
    /// Returns the detected file encoding.
    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }
}

/// Samples the leading bytes of `path` to detect encoding and reject binary or empty files.
///
/// Returning `Ok(None)` lets the caller fall back to `preview()` (empty files return an empty
/// `PreviewContent::Text`, while binary files return `PreviewContent::MetadataOnly`).
pub fn open_text_stream(
    reader: Arc<dyn HostFileReader>,
    path: PathBuf,
    language: Option<String>,
) -> Result<Option<StreamedTextSource>> {
    let sample = reader.read_chunk(&path, 0, ENCODING_SAMPLE_BYTES)?;
    if sample.total_size == 0 || sample.bytes.is_empty() {
        return Ok(None);
    }
    let Some(encoding) = detect_encoding(&sample.bytes, sample.eof) else {
        return Ok(None);
    };
    Ok(Some(StreamedTextSource {
        reader,
        path,
        total_size: sample.total_size,
        encoding,
        language,
    }))
}

impl ChunkedTextSource for StreamedTextSource {
    fn total_size(&self) -> u64 {
        self.total_size
    }

    fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    fn read_chunk(&self, byte_offset: u64, max_bytes: usize) -> Result<TextChunk> {
        let bom_len = self.encoding.bom_len();
        let mut start = byte_offset.max(bom_len);
        if start >= self.total_size || max_bytes == 0 {
            let clamped = start.min(self.total_size);
            return Ok(TextChunk {
                text: String::new(),
                start_offset: clamped,
                next_offset: clamped,
                total_size: self.total_size,
                eof: start >= self.total_size,
            });
        }

        match self.encoding {
            TextEncoding::Utf8 | TextEncoding::Utf8Bom => self.read_utf8_chunk(start, max_bytes),
            TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
                let rel = start - bom_len;
                if !rel.is_multiple_of(2) {
                    start = start.saturating_add(1);
                }
                if start >= self.total_size {
                    return Ok(TextChunk {
                        text: String::new(),
                        start_offset: self.total_size,
                        next_offset: self.total_size,
                        total_size: self.total_size,
                        eof: true,
                    });
                }
                let big_endian = self.encoding == TextEncoding::Utf16Be;
                self.read_utf16_chunk(start, max_bytes, big_endian)
            }
        }
    }
}

impl StreamedTextSource {
    fn read_utf8_chunk(&self, mut start: u64, max_bytes: usize) -> Result<TextChunk> {
        let bom_len = self.encoding.bom_len();
        let mut raw = self.reader.read_chunk(&self.path, start, max_bytes)?;

        // When starting mid-file, skip up to 3 leading UTF-8 continuation bytes.
        let mut skip = 0usize;
        if start > bom_len {
            while skip < 3 && skip < raw.bytes.len() && (raw.bytes[skip] & 0xC0) == 0x80 {
                skip += 1;
            }
        }

        // If `max_bytes` was tiny (1..=3) and consisted solely of continuation bytes, step past
        // them once so the caller always receives forward progress.
        if skip == raw.bytes.len() && !raw.eof && skip > 0 {
            start = start.saturating_add(skip as u64);
            raw = self.reader.read_chunk(&self.path, start, max_bytes)?;
            skip = 0;
        }

        let actual_start = start.saturating_add(skip as u64);
        let slice = &raw.bytes[skip..];
        if slice.is_empty() {
            let next_offset = if raw.eof {
                self.total_size
            } else {
                actual_start.min(self.total_size)
            };
            return Ok(TextChunk {
                text: String::new(),
                start_offset: actual_start.min(self.total_size),
                next_offset,
                total_size: self.total_size,
                eof: next_offset >= self.total_size,
            });
        }

        let (mut text, mut consumed) = match std::str::from_utf8(slice) {
            Ok(s) => (s.to_owned(), slice.len()),
            Err(err) if !raw.eof && err.error_len().is_none() => {
                let valid = err.valid_up_to();
                let s = std::str::from_utf8(&slice[..valid]).expect("valid utf-8 prefix");
                (s.to_owned(), valid)
            }
            Err(_) => {
                let safe_len = if raw.eof {
                    slice.len()
                } else {
                    trim_trailing_incomplete_utf8(slice)
                };
                (
                    String::from_utf8_lossy(&slice[..safe_len]).into_owned(),
                    safe_len,
                )
            }
        };

        // Guard against stalling when caller requests fewer bytes than the next code point.
        if consumed == 0 && !raw.eof {
            let mut probe_len = max_bytes.max(4);
            if probe_len > 4 {
                probe_len = 4;
            }
            let probe = self
                .reader
                .read_chunk(&self.path, actual_start, probe_len)?;
            if !probe.bytes.is_empty() {
                let (char_text, char_len) = decode_first_utf8_unit(&probe.bytes);
                text = char_text;
                consumed = char_len;
                let next_offset = actual_start
                    .saturating_add(consumed as u64)
                    .min(self.total_size);
                return Ok(TextChunk {
                    text,
                    start_offset: actual_start,
                    next_offset,
                    total_size: self.total_size,
                    eof: next_offset >= self.total_size,
                });
            }
        }

        // When not at EOF, prefer ending on a newline appearing in the second half of the chunk.
        if !raw.eof
            && let Some(nl_pos) = text.rfind('\n')
        {
            let candidate = nl_pos + 1;
            if candidate > 0 && candidate >= text.len() / 2 && text.is_char_boundary(candidate) {
                text.truncate(candidate);
                consumed = candidate;
            }
        }

        let next_offset = if raw.eof && skip + consumed == raw.bytes.len() {
            self.total_size
        } else {
            actual_start
                .saturating_add(consumed as u64)
                .min(self.total_size)
        };
        Ok(TextChunk {
            text,
            start_offset: actual_start,
            next_offset,
            total_size: self.total_size,
            eof: next_offset >= self.total_size,
        })
    }

    fn read_utf16_chunk(
        &self,
        mut start: u64,
        max_bytes: usize,
        big_endian: bool,
    ) -> Result<TextChunk> {
        let bom_len = self.encoding.bom_len();
        let read_len = max_bytes.max(2);
        let raw = self.reader.read_chunk(&self.path, start, read_len)?;
        if raw.bytes.is_empty() {
            let next_offset = if raw.eof { self.total_size } else { start };
            return Ok(TextChunk {
                text: String::new(),
                start_offset: start.min(self.total_size),
                next_offset: next_offset.min(self.total_size),
                total_size: self.total_size,
                eof: next_offset >= self.total_size,
            });
        }

        let read_unit = |pair: [u8; 2]| {
            if big_endian {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        };

        let even_len = raw.bytes.len() - (raw.bytes.len() % 2);
        let mut units: Vec<u16> = raw.bytes[..even_len]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(read_unit)
            .collect();

        // When starting mid-file, skip a leading low surrogate so we align to a scalar boundary.
        let mut unit_start = 0usize;
        if start > bom_len
            && units
                .first()
                .is_some_and(|&u| (0xDC00..=0xDFFF).contains(&u))
        {
            unit_start = 1;
            start = start.saturating_add(2);
        }
        units.drain(..unit_start);

        let mut text = String::new();
        let mut idx = 0usize;
        let mut last_newline: Option<(usize, usize)> = None; // (text_byte_len, units_consumed)
        while idx < units.len() {
            let u = units[idx];
            if (0xD800..=0xDBFF).contains(&u) {
                if idx + 1 < units.len() {
                    let lo = units[idx + 1];
                    if (0xDC00..=0xDFFF).contains(&lo) {
                        let combined =
                            0x1_0000 + (((u32::from(u) - 0xD800) << 10) | (u32::from(lo) - 0xDC00));
                        if let Some(ch) = char::from_u32(combined) {
                            text.push(ch);
                        }
                        idx += 2;
                    } else {
                        text.push(std::char::REPLACEMENT_CHARACTER);
                        idx += 1;
                    }
                } else if !raw.eof {
                    // High surrogate split across chunk boundary: back off 2 bytes.
                    break;
                } else {
                    text.push(std::char::REPLACEMENT_CHARACTER);
                    idx += 1;
                }
            } else if (0xDC00..=0xDFFF).contains(&u) {
                text.push(std::char::REPLACEMENT_CHARACTER);
                idx += 1;
            } else if let Some(ch) = char::from_u32(u32::from(u)) {
                text.push(ch);
                idx += 1;
                if ch == '\n' {
                    last_newline = Some((text.len(), idx));
                }
            }
        }

        // If a surrogate pair straddled a 2-byte max_bytes request, read 2 more bytes once.
        if idx == 0 && !raw.eof && units.len() == 1 && (0xD800..=0xDBFF).contains(&units[0]) {
            let probe = self.reader.read_chunk(&self.path, start, 4)?;
            if probe.bytes.len() >= 4 {
                let hi = read_unit([probe.bytes[0], probe.bytes[1]]);
                let lo = read_unit([probe.bytes[2], probe.bytes[3]]);
                if (0xDC00..=0xDFFF).contains(&lo) {
                    let combined =
                        0x1_0000 + (((u32::from(hi) - 0xD800) << 10) | (u32::from(lo) - 0xDC00));
                    if let Some(ch) = char::from_u32(combined) {
                        text.push(ch);
                    }
                    let next_offset = start.saturating_add(4).min(self.total_size);
                    return Ok(TextChunk {
                        text,
                        start_offset: start,
                        next_offset,
                        total_size: self.total_size,
                        eof: next_offset >= self.total_size,
                    });
                }
            }
        }

        let total_decoded_units = idx;
        if !raw.eof
            && let Some((nl_len, nl_units)) = last_newline
            && nl_units > 0
            && nl_units >= total_decoded_units / 2
        {
            text.truncate(nl_len);
            idx = nl_units;
        }

        let consumed_bytes = (idx as u64) * 2;
        let next_offset = if raw.eof && idx == units.len() {
            self.total_size
        } else {
            start.saturating_add(consumed_bytes).min(self.total_size)
        };
        Ok(TextChunk {
            text,
            start_offset: start.min(self.total_size),
            next_offset,
            total_size: self.total_size,
            eof: next_offset >= self.total_size,
        })
    }
}

fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=3.min(len) {
        let lead = bytes[len - back];
        if (lead & 0xC0) == 0x80 {
            continue;
        }
        let expected = if lead & 0xE0 == 0xC0 {
            2
        } else if lead & 0xF0 == 0xE0 {
            3
        } else if lead & 0xF8 == 0xF0 {
            4
        } else {
            return len;
        };
        return if back < expected { len - back } else { len };
    }
    len
}

fn decode_first_utf8_unit(bytes: &[u8]) -> (String, usize) {
    match std::str::from_utf8(bytes) {
        Ok(s) => {
            let ch = s.chars().next().expect("non-empty utf-8");
            (ch.to_string(), ch.len_utf8())
        }
        Err(err) if err.valid_up_to() > 0 => {
            let s = std::str::from_utf8(&bytes[..err.valid_up_to()]).expect("valid prefix");
            let ch = s.chars().next().expect("non-empty utf-8");
            (ch.to_string(), ch.len_utf8())
        }
        Err(err) => {
            let bad_len = err.error_len().unwrap_or(bytes.len()).max(1);
            (std::char::REPLACEMENT_CHARACTER.to_string(), bad_len)
        }
    }
}

/// Appends a user-facing truncation suffix when `truncated` is `true`.
pub fn format_preview_text(mut text: String, truncated: bool, max_kb: u64) -> String {
    if truncated {
        text.push_str(&format!("\n\n…（内容较长，仅预览前 {max_kb} KB）"));
    }
    text
}
