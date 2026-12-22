//! Pure formatting, keystroke conversion, and geometry helper utilities.

use chrono::{DateTime, Local};
use gpui_kit::{Bounds, Keystroke, Pixels, point, px, size};
use nianlai_ext_sdk::{FileCategory, HotkeySpec};
use nianlai_index::ExclusionRuleKind;
use nianlai_platform::{PhysRect, phys_to_logical};

/// Truncates `path` in the middle on Unicode character boundaries, preserving head and tail.
pub fn truncate_middle_path(path: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = path.chars().count();
    if total <= max_chars {
        return path.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let keep = max_chars - 1;
    let head_len = keep / 2;
    let tail_len = keep - head_len;

    let mut out = String::with_capacity(max_chars * 4);
    for ch in path.chars().take(head_len) {
        out.push(ch);
    }
    out.push('…');
    for ch in path.chars().skip(total - tail_len) {
        out.push(ch);
    }
    out
}

/// Formats a byte count into human-readable `B`, `KB`, `MB`, or `GB` units.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else if (bytes as f64) < GB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{:.2} GB", bytes as f64 / GB)
    }
}

/// Formats a Unix timestamp in seconds or milliseconds into local `"YYYY-MM-DD HH:MM"`.
///
/// Returns `"—"` for non-positive or out-of-range timestamps.
pub fn format_timestamp(ts_secs_or_ms: i64) -> String {
    if ts_secs_or_ms <= 0 {
        return "—".to_owned();
    }
    let dt = if ts_secs_or_ms >= 100_000_000_000 {
        DateTime::from_timestamp_millis(ts_secs_or_ms)
    } else {
        DateTime::from_timestamp(ts_secs_or_ms, 0)
    };
    match dt {
        Some(utc) => utc
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        None => "—".to_owned(),
    }
}

/// Converts a GPUI [`Keystroke`] into a [`HotkeySpec`], ignoring bare modifier presses.
pub fn keystroke_to_hotkey_spec(ks: &Keystroke) -> Option<HotkeySpec> {
    let raw = ks.key.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "control"
            | "ctrl"
            | "alt"
            | "option"
            | "shift"
            | "super"
            | "meta"
            | "win"
            | "platform"
            | "cmd"
            | "command"
            | "fn"
            | "function"
            | "capslock"
            | "numlock"
            | "scrolllock"
    ) {
        return None;
    }

    let key = normalize_key_token(raw, &lower)?;
    Some(HotkeySpec {
        ctrl: ks.modifiers.control,
        alt: ks.modifiers.alt,
        shift: ks.modifiers.shift,
        meta: ks.modifiers.platform,
        key,
    })
}

fn normalize_key_token(raw: &str, lower: &str) -> Option<String> {
    if raw == " " {
        return Some("Space".to_owned());
    }
    if raw.contains('+') {
        return Some("Plus".to_owned());
    }
    let normalized = match lower {
        "space" => "Space".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "escape" | "esc" => "Escape".to_owned(),
        "tab" => "Tab".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "insert" | "ins" => "Insert".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" | "pgup" => "PageUp".to_owned(),
        "pagedown" | "pgdown" => "PageDown".to_owned(),
        "up" | "arrowup" => "Up".to_owned(),
        "down" | "arrowdown" => "Down".to_owned(),
        "left" | "arrowleft" => "Left".to_owned(),
        "right" | "arrowright" => "Right".to_owned(),
        "-" | "minus" => "Minus".to_owned(),
        _ if lower.len() == 1 && lower.as_bytes()[0].is_ascii_alphabetic() => {
            lower.to_ascii_uppercase()
        }
        _ if lower.len() == 1 && lower.as_bytes()[0].is_ascii_digit() => lower.to_owned(),
        _ if is_function_key(lower) => lower.to_ascii_uppercase(),
        _ => raw.to_owned(),
    };
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Returns `true` when `spec` is safe for global hotkey registration
/// (includes a modifier key or uses function key `F1`–`F24`).
pub fn is_valid_global_hotkey(spec: &HotkeySpec) -> bool {
    spec.ctrl
        || spec.alt
        || spec.shift
        || spec.meta
        || is_function_key(&spec.key.to_ascii_lowercase())
}

fn is_function_key(lower: &str) -> bool {
    let Some(rest) = lower.strip_prefix('f') else {
        return false;
    };
    matches!(rest.parse::<u8>(), Ok(1..=24))
}

/// Returns the Chinese label for `category`.
pub fn format_category_label(category: FileCategory) -> &'static str {
    category.label()
}

/// Parses a persisted exclusion rule kind string into [`ExclusionRuleKind`].
pub fn exclusion_rule_kind_from_str(raw: &str) -> ExclusionRuleKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dir" | "directory" => ExclusionRuleKind::Directory,
        "ext" | "extension" => ExclusionRuleKind::Extension,
        _ => ExclusionRuleKind::GlobPattern,
    }
}

/// Encodes an [`ExclusionRuleKind`] into its persisted SQLite string representation.
pub fn exclusion_rule_kind_to_str(kind: ExclusionRuleKind) -> &'static str {
    match kind {
        ExclusionRuleKind::Directory => "dir",
        ExclusionRuleKind::GlobPattern => "glob",
        ExclusionRuleKind::Extension => "ext",
    }
}

/// Returns the Chinese label for an [`ExclusionRuleKind`].
pub fn exclusion_rule_kind_label(kind: ExclusionRuleKind) -> &'static str {
    match kind {
        ExclusionRuleKind::Directory => "目录",
        ExclusionRuleKind::GlobPattern => "通配符",
        ExclusionRuleKind::Extension => "扩展名",
    }
}

/// Converts a physical display rectangle into GPUI logical [`Bounds<Pixels>`].
pub fn physical_to_logical_bounds(rect: PhysRect, dpi: u32) -> Bounds<Pixels> {
    let logical = phys_to_logical(rect, dpi);
    Bounds {
        origin: point(px(logical.x), px(logical.y)),
        size: size(px(logical.w), px(logical.h)),
    }
}
