//! Serializable global hotkey specification with case-insensitive normalization.

use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use crate::error::{NianovaError, Result};

/// Logical keyboard shortcut combination.
///
/// Equality and hashing ignore ASCII casing and surrounding whitespace in `key`
/// so `Alt+space` and `Alt+Space` are treated as identical.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: String,
}

impl HotkeySpec {
    /// Parses a `+`-separated shortcut string such as `"Alt+Space"` or `"Ctrl+Shift+P"`.
    pub fn parse(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(NianovaError::InvalidInput("hotkey cannot be empty".into()));
        }

        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut meta = false;
        let mut key: Option<String> = None;

        for raw_part in trimmed.split('+') {
            let part = raw_part.trim();
            if part.is_empty() {
                return Err(NianovaError::InvalidInput(format!(
                    "hotkey contains empty token: {s:?}"
                )));
            }
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => {
                    if ctrl {
                        return Err(NianovaError::InvalidInput(format!(
                            "duplicate Ctrl modifier in hotkey: {s:?}"
                        )));
                    }
                    ctrl = true;
                }
                "alt" | "option" => {
                    if alt {
                        return Err(NianovaError::InvalidInput(format!(
                            "duplicate Alt modifier in hotkey: {s:?}"
                        )));
                    }
                    alt = true;
                }
                "shift" => {
                    if shift {
                        return Err(NianovaError::InvalidInput(format!(
                            "duplicate Shift modifier in hotkey: {s:?}"
                        )));
                    }
                    shift = true;
                }
                "meta" | "win" | "super" | "cmd" | "command" => {
                    if meta {
                        return Err(NianovaError::InvalidInput(format!(
                            "duplicate Meta modifier in hotkey: {s:?}"
                        )));
                    }
                    meta = true;
                }
                _ => {
                    if key.is_some() {
                        return Err(NianovaError::InvalidInput(format!(
                            "hotkey contains multiple keys: {s:?}"
                        )));
                    }
                    key = Some(format_key_display(part));
                }
            }
        }

        let key = key.ok_or_else(|| {
            NianovaError::InvalidInput(format!("hotkey must include a non-modifier key: {s:?}"))
        })?;

        Ok(Self {
            ctrl,
            alt,
            shift,
            meta,
            key,
        })
    }

    /// Returns a canonical lowercase string including modifiers (e.g. `"ctrl+shift+p"`).
    pub fn canonical_key(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("ctrl");
        }
        if self.alt {
            parts.push("alt");
        }
        if self.shift {
            parts.push("shift");
        }
        if self.meta {
            parts.push("meta");
        }
        let normalized_key = normalize_key_alias(self.key.trim());
        parts.push(&normalized_key);
        parts.join("+")
    }

    /// Formats the hotkey for UI display (e.g. `"Alt+Space"`, `"Ctrl+Shift+P"`).
    pub fn display(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.meta {
            parts.push("Meta");
        }
        let formatted_key = format_key_display(self.key.trim());
        parts.push(&formatted_key);
        parts.join("+")
    }
}

impl PartialEq for HotkeySpec {
    fn eq(&self, other: &Self) -> bool {
        self.ctrl == other.ctrl
            && self.alt == other.alt
            && self.shift == other.shift
            && self.meta == other.meta
            && normalize_key_alias(self.key.trim()) == normalize_key_alias(other.key.trim())
    }
}

impl Eq for HotkeySpec {}

impl Hash for HotkeySpec {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.ctrl.hash(state);
        self.alt.hash(state);
        self.shift.hash(state);
        self.meta.hash(state);
        normalize_key_alias(self.key.trim()).hash(state);
    }
}

fn normalize_key_alias(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        "esc" => "escape".into(),
        "return" => "enter".into(),
        "del" => "delete".into(),
        "ins" => "insert".into(),
        "pgup" => "pageup".into(),
        "pgdown" => "pagedown".into(),
        "arrowup" => "up".into(),
        "arrowdown" => "down".into(),
        "arrowleft" => "left".into(),
        "arrowright" => "right".into(),
        _ => lower,
    }
}

fn format_key_display(key: &str) -> String {
    let lower = normalize_key_alias(key);
    match lower.as_str() {
        "space" => "Space".into(),
        "enter" => "Enter".into(),
        "escape" => "Escape".into(),
        "tab" => "Tab".into(),
        "backspace" => "Backspace".into(),
        "delete" => "Delete".into(),
        "insert" => "Insert".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "plus" => "Plus".into(),
        "minus" => "Minus".into(),
        _ if lower.len() == 1 && lower.as_bytes()[0].is_ascii_alphabetic() => {
            lower.to_ascii_uppercase()
        }
        _ if is_function_key(&lower) => lower.to_ascii_uppercase(),
        _ => {
            let trimmed = key.trim();
            let mut chars = trimmed.chars();
            match chars.next() {
                Some(first) if first.is_ascii_lowercase() && trimmed.is_ascii() => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                _ => trimmed.to_string(),
            }
        }
    }
}

fn is_function_key(lower: &str) -> bool {
    let Some(rest) = lower.strip_prefix('f') else {
        return false;
    };
    matches!(rest.parse::<u8>(), Ok(1..=24))
}
