//! Pure domain models, constants, hashing, filtering, and thumbnail helpers for clipboard history.

use std::io::Cursor;
use std::time::Duration;

use chrono::{DateTime, Local};
use image::ImageFormat;
use nianova_ext_sdk::{BlobRef, ClipboardPayload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const EXT_CLIPBOARD_ID: &str = "official.clipboard";
pub const CMD_CLIPBOARD_TOGGLE: &str = "official.clipboard.toggle";
pub const CMD_CLIPBOARD_COPY_FILE: &str = "official.clipboard.copy_file";
pub const HOTKEY_CLIPBOARD_TOGGLE: &str = "official.clipboard.hotkey.toggle";
pub const ACTION_CLIPBOARD_COPY_FILE: &str = "official.clipboard.action.copy_file";

pub(crate) const HISTORY_INDEX_KEY: &str = "history-index.json";
pub(crate) const SETTING_CONFIG_KEY: &str = "settings";
pub(crate) const THUMBNAIL_MAX_PX: u32 = 320;
pub(crate) const SELF_WRITE_WINDOW: Duration = Duration::from_secs(2);

pub const MIN_MAX_ITEMS: usize = 50;
pub const MAX_MAX_ITEMS: usize = 1000;
pub const DEFAULT_MAX_ITEMS: usize = 200;
pub const MAX_ITEMS_PRESETS: &[usize] = &[100, 200, 500, 1000];

pub const MIN_MAX_STORAGE_MB: u32 = 20;
pub const MAX_MAX_STORAGE_MB: u32 = 500;
pub const DEFAULT_MAX_STORAGE_MB: u32 = 100;
pub const MAX_STORAGE_MB_PRESETS: &[u32] = &[50, 100, 200, 500];

pub const MIN_MAX_IMAGE_MB: u32 = 1;
pub const MAX_MAX_IMAGE_MB: u32 = 50;
pub const DEFAULT_MAX_IMAGE_MB: u32 = 10;
pub const MAX_IMAGE_MB_PRESETS: &[u32] = &[5, 10, 20, 50];

pub const MIN_MAX_TEXT_KB: usize = 32;
pub const MAX_MAX_TEXT_KB: usize = 2048;
pub const DEFAULT_MAX_TEXT_KB: usize = 512;

/// Text payloads larger than this threshold are stored in an external blob rather than inline.
pub const INLINE_TEXT_MAX_BYTES: usize = 4 * 1024;
/// Maximum byte length of the inline preview stored for externalized text records.
pub(crate) const TEXT_PREVIEW_MAX_BYTES: usize = 512;

/// Filter tab shown in the clipboard popup panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClipboardFilter {
    #[default]
    All,
    Text,
    Image,
    Files,
    Pinned,
}

const ALL_FILTERS: &[ClipboardFilter] = &[
    ClipboardFilter::All,
    ClipboardFilter::Text,
    ClipboardFilter::Image,
    ClipboardFilter::Files,
    ClipboardFilter::Pinned,
];

impl ClipboardFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Text => "文本",
            Self::Image => "图片",
            Self::Files => "文件",
            Self::Pinned => "已收藏",
        }
    }

    pub fn all() -> &'static [ClipboardFilter] {
        ALL_FILTERS
    }
}

/// Persisted payload metadata of a single clipboard record.
///
/// Images only store portable [`BlobRef`] pointers — never absolute filesystem paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardRecordKind {
    Text {
        /// 短文本（<= 4 KiB）存完整原文；大文本（> 4 KiB）存截断摘要/预览（<= 512 B UTF-8 安全边界）。
        text: String,
        char_count: usize,
        truncated: bool,
        /// 大文本（> 4 KiB）外置的逻辑 BlobRef；短文本或旧版内联记录为 None。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_blob: Option<BlobRef>,
    },
    Image {
        width: u32,
        height: u32,
        byte_size: u64,
        image_blob: BlobRef,
        thumb_blob: Option<BlobRef>,
    },
    Files {
        paths: Vec<String>,
    },
}

impl ClipboardRecordKind {
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Text { .. } => "文本",
            Self::Image { .. } => "图片",
            Self::Files { .. } => "文件",
        }
    }

    pub fn summary(&self, max_chars: usize) -> String {
        match self {
            Self::Text { text, .. } => single_line_preview(text, max_chars),
            Self::Image { width, height, .. } => {
                if *width > 0 && *height > 0 {
                    format!("图片 {width} × {height}")
                } else {
                    "图片".to_owned()
                }
            }
            Self::Files { paths } => {
                let first_name = paths
                    .first()
                    .map(|p| display_file_name(p))
                    .unwrap_or_else(|| "文件".to_owned());
                if paths.len() <= 1 {
                    single_line_preview(&first_name, max_chars)
                } else {
                    single_line_preview(
                        &format!("{first_name} 等 {} 个项目", paths.len()),
                        max_chars,
                    )
                }
            }
        }
    }

    pub fn detail_meta(&self) -> String {
        match self {
            Self::Text {
                char_count,
                truncated,
                ..
            } => {
                if *truncated {
                    format!("{char_count} 字符（已截断）")
                } else {
                    format!("{char_count} 字符")
                }
            }
            Self::Image {
                width,
                height,
                byte_size,
                ..
            } => {
                if *width > 0 && *height > 0 {
                    format!("{width}×{height} · {}", format_bytes(*byte_size))
                } else {
                    format_bytes(*byte_size)
                }
            }
            Self::Files { paths } => format!("{} 个文件", paths.len()),
        }
    }
}

/// Single entry in the persisted clipboard history index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardRecord {
    pub id: String,
    pub hash: String,
    pub kind: ClipboardRecordKind,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub approx_bytes: u64,
}

/// User-configurable clipboard retention and behavior settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardSettings {
    pub max_items: usize,
    pub max_storage_mb: u32,
    pub max_image_mb: u32,
    pub max_text_kb: usize,
    pub paste_after_select: bool,
    /// Legacy setting. System privacy markers are always honored.
    pub skip_sensitive: bool,
    pub dedup_update_time: bool,
}

impl Default for ClipboardSettings {
    fn default() -> Self {
        Self {
            max_items: DEFAULT_MAX_ITEMS,
            max_storage_mb: DEFAULT_MAX_STORAGE_MB,
            max_image_mb: DEFAULT_MAX_IMAGE_MB,
            max_text_kb: DEFAULT_MAX_TEXT_KB,
            paste_after_select: true,
            skip_sensitive: true,
            dedup_update_time: true,
        }
    }
}

impl ClipboardSettings {
    /// Enforces system privacy protections and clamps retention limits.
    pub fn sanitized(mut self) -> Self {
        self.skip_sensitive = true;
        self.max_items = self.max_items.clamp(MIN_MAX_ITEMS, MAX_MAX_ITEMS);
        self.max_storage_mb = self
            .max_storage_mb
            .clamp(MIN_MAX_STORAGE_MB, MAX_MAX_STORAGE_MB);
        self.max_image_mb = self.max_image_mb.clamp(MIN_MAX_IMAGE_MB, MAX_MAX_IMAGE_MB);
        self.max_text_kb = self.max_text_kb.clamp(MIN_MAX_TEXT_KB, MAX_MAX_TEXT_KB);
        self
    }

    pub fn max_storage_bytes(&self) -> u64 {
        u64::from(self.max_storage_mb) * 1024 * 1024
    }

    pub fn max_image_bytes(&self) -> u64 {
        u64::from(self.max_image_mb) * 1024 * 1024
    }

    pub fn max_text_bytes(&self) -> usize {
        self.max_text_kb.saturating_mul(1024)
    }
}

fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Computes a deterministic 64-char lowercase hex SHA-256 hash for `payload`.
///
/// File lists are sorted and joined with `\0` so identical file selections hash equally
/// regardless of OS enumeration order.
pub fn compute_payload_hash(payload: &ClipboardPayload) -> String {
    let mut hasher = Sha256::new();
    match payload {
        ClipboardPayload::Text(text) => {
            hasher.update(b"text\0");
            hasher.update(text.as_bytes());
        }
        ClipboardPayload::ImagePng { png_bytes, .. } => {
            hasher.update(b"image\0");
            hasher.update(png_bytes);
        }
        ClipboardPayload::Files(paths) => {
            hasher.update(b"files\0");
            let mut sorted: Vec<&str> = paths.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            for (idx, p) in sorted.iter().enumerate() {
                if idx > 0 {
                    hasher.update(b"\0");
                }
                hasher.update(p.as_bytes());
            }
        }
    }
    bytes_to_lower_hex(&hasher.finalize())
}

/// Truncates `text` to at most `max_bytes` along a valid UTF-8 character boundary.
///
/// Returns `(result, truncated)`.
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

/// Generates a bounded PNG thumbnail capped at `max_px` along the longer edge.
///
/// Returns `None` if decoding or encoding fails.
pub fn make_thumbnail_png(png_bytes: &[u8], max_px: u32) -> Option<Vec<u8>> {
    if png_bytes.is_empty() || max_px == 0 {
        return None;
    }
    let img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png).ok()?;
    let thumb = if img.width() > max_px || img.height() > max_px {
        img.thumbnail(max_px, max_px)
    } else {
        img
    };
    let mut buf = Cursor::new(Vec::new());
    thumb.write_to(&mut buf, ImageFormat::Png).ok()?;
    Some(buf.into_inner())
}

/// Extracts `(width, height)` from a PNG buffer when dimensions are missing (`0`).
pub fn png_dimensions(png_bytes: &[u8]) -> Option<(u32, u32)> {
    let reader = image::ImageReader::with_format(Cursor::new(png_bytes), ImageFormat::Png);
    reader.into_dimensions().ok()
}

/// Filters `records` by tab and search query, ordered by descending recency.
pub fn filter_records(
    records: &[ClipboardRecord],
    filter: ClipboardFilter,
    query: &str,
) -> Vec<ClipboardRecord> {
    let needle = query.trim().to_lowercase();
    let mut out: Vec<ClipboardRecord> = records
        .iter()
        .filter(|rec| match filter {
            ClipboardFilter::All => true,
            ClipboardFilter::Text => matches!(rec.kind, ClipboardRecordKind::Text { .. }),
            ClipboardFilter::Image => matches!(rec.kind, ClipboardRecordKind::Image { .. }),
            ClipboardFilter::Files => matches!(rec.kind, ClipboardRecordKind::Files { .. }),
            ClipboardFilter::Pinned => rec.pinned,
        })
        .filter(|rec| {
            if needle.is_empty() {
                return true;
            }
            match &rec.kind {
                ClipboardRecordKind::Text { text, .. } => text.to_lowercase().contains(&needle),
                ClipboardRecordKind::Image { width, height, .. } => {
                    let meta = format!("图片 image {width}x{height} {width}×{height}");
                    meta.to_lowercase().contains(&needle)
                }
                ClipboardRecordKind::Files { paths } => {
                    paths.iter().any(|p| p.to_lowercase().contains(&needle))
                }
            }
        })
        .cloned()
        .collect();

    out.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

/// Computes indices of unpinned records to evict so count and byte limits hold.
///
/// Pinned records are never selected for eviction.
pub fn select_eviction_ids(
    records: &[ClipboardRecord],
    settings: &ClipboardSettings,
) -> Vec<String> {
    let max_items = settings.max_items;
    let max_bytes = settings.max_storage_bytes();
    let mut total_count = records.len();
    let mut total_bytes: u64 = records.iter().map(|r| r.approx_bytes).sum();

    if total_count <= max_items && total_bytes <= max_bytes {
        return Vec::new();
    }

    let mut candidates: Vec<(i64, i64, &str, u64)> = records
        .iter()
        .filter(|r| !r.pinned)
        .map(|r| (r.updated_at, r.created_at, r.id.as_str(), r.approx_bytes))
        .collect();
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });

    let mut evicted = Vec::new();
    for (_, _, id, bytes) in candidates {
        if total_count <= max_items && total_bytes <= max_bytes {
            break;
        }
        total_count = total_count.saturating_sub(1);
        total_bytes = total_bytes.saturating_sub(bytes);
        evicted.push(id.to_owned());
    }
    evicted
}

/// Returns the filename portion of a path string without accessing the filesystem.
pub fn display_file_name(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return path.to_owned();
    }
    trimmed
        .rsplit(['\\', '/'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_owned()
}

/// Normalizes multi-line text into a compact single-line preview capped at `max_chars`.
pub fn single_line_preview(text: &str, max_chars: usize) -> String {
    let mut collapsed = String::with_capacity(text.len().min(max_chars.saturating_mul(4)));
    let mut prev_ws = false;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                if count >= max_chars {
                    truncated = true;
                    break;
                }
                collapsed.push(' ');
                count += 1;
                prev_ws = true;
            }
        } else {
            if count >= max_chars {
                truncated = true;
                break;
            }
            collapsed.push(ch);
            count += 1;
            prev_ws = false;
        }
    }
    if truncated {
        collapsed.push('…');
    }
    collapsed
}

/// Formats byte counts using binary units for compact display.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a unix-millisecond timestamp into a compact local time label.
pub fn format_short_time(ts_ms: i64) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(ts_ms) else {
        return String::new();
    };
    let local = utc.with_timezone(&Local);
    let now = Local::now();
    if local.date_naive() == now.date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m-%d %H:%M").to_string()
    }
}
