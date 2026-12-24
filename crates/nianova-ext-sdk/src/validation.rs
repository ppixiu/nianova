//! Validation helpers for logical storage segments and namespaced identifiers.

use crate::error::{NianovaError, Result};

const MAX_SEGMENT_BYTES: usize = 128;
const MAX_NAMESPACED_ID_BYTES: usize = 255;

/// Validates a single logical path segment (namespace, directory name, or blob key).
///
/// Rejects empty strings, segments longer than 128 bytes, whitespace, `..`, path
/// separators, `:`, Windows-illegal filename characters, control/NUL characters,
/// trailing dots or spaces, and Windows reserved device names (including with
/// extensions such as `CON.txt`).
pub fn validate_safe_segment(s: &str) -> Result<()> {
    if s.is_empty() {
        return Err(NianovaError::InvalidKey("segment cannot be empty".into()));
    }
    if s.len() > MAX_SEGMENT_BYTES {
        return Err(NianovaError::InvalidKey(format!(
            "segment exceeds maximum length of {MAX_SEGMENT_BYTES} bytes: {s:?}"
        )));
    }
    if s.contains("..") {
        return Err(NianovaError::InvalidKey(format!(
            "segment cannot contain '..': {s:?}"
        )));
    }
    if s.ends_with('.') || s.ends_with(' ') {
        return Err(NianovaError::InvalidKey(format!(
            "segment cannot end with '.' or space: {s:?}"
        )));
    }
    for ch in s.chars() {
        if ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        {
            return Err(NianovaError::InvalidKey(format!(
                "segment contains forbidden character {ch:?}: {s:?}"
            )));
        }
    }
    if is_windows_reserved_name(s) {
        return Err(NianovaError::InvalidKey(format!(
            "segment uses Windows reserved device name: {s:?}"
        )));
    }
    Ok(())
}

/// Validates a namespaced identifier such as `official.clipboard` or
/// `official.capture.pin_image`.
///
/// Permits lowercase ASCII letters, ASCII digits, `.`, `-`, and `_`. Rejects
/// empty strings, total lengths over 255 bytes, segments over 128 bytes,
/// leading/trailing dots, empty segments, path traversal, forbidden characters,
/// and any dot-separated segment matching a Windows reserved device name.
pub fn validate_namespaced_id(s: &str) -> Result<()> {
    if s.is_empty() {
        return Err(NianovaError::InvalidKey(
            "namespaced id cannot be empty".into(),
        ));
    }
    if s.len() > MAX_NAMESPACED_ID_BYTES {
        return Err(NianovaError::InvalidKey(format!(
            "namespaced id exceeds maximum length of {MAX_NAMESPACED_ID_BYTES} bytes: {s:?}"
        )));
    }
    if s.starts_with('.') || s.ends_with('.') {
        return Err(NianovaError::InvalidKey(format!(
            "namespaced id cannot start or end with '.': {s:?}"
        )));
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(NianovaError::InvalidKey(format!(
            "namespaced id must contain only lowercase ASCII letters, digits, '.', '-', or '_': {s:?}"
        )));
    }
    for part in s.split('.') {
        validate_safe_segment(part)?;
    }
    Ok(())
}

/// Returns `true` if `name` matches a Windows reserved device name (case-insensitively),
/// accounting for trailing spaces, extensions (e.g. `CON .txt`), `CONIN$`/`CONOUT$`,
/// `COM1`..`COM9`/`LPT1`..`LPT9`, and Unicode superscript variants `COM¹`/`COM²`/`COM³`
/// and `LPT¹`/`LPT²`/`LPT³`.
pub fn is_windows_reserved_name(name: &str) -> bool {
    let trimmed = name.trim_end();
    let stem = trimmed.split('.').next().unwrap_or(trimmed).trim_end();
    if stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
        || stem.eq_ignore_ascii_case("CONIN$")
        || stem.eq_ignore_ascii_case("CONOUT$")
    {
        return true;
    }
    if let Some(prefix) = stem.get(..3)
        && (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
    {
        return matches!(
            &stem[3..],
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        );
    }
    false
}
