//! Static brand assets and Material 3 theme JSON loader for Nianova.

use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};
use gpui_kit::component::{Theme, ThemeConfig, highlighter::HighlightTheme};
use gpui_kit::{App, Hsla, Image, ImageFormat, ImageSource, SharedString, px, rgb};
use nianova_core::ThemeId;

const NIANOVA_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/nianova.png");
const NIANOVA_MASCOT_PNG: &[u8] = include_bytes!("../../../assets/mascot/nianova-mascot.png");

const THEME_TEAL_JSON: &str = include_str!("../../../assets/themes/teal.json");
const THEME_INDIGO_JSON: &str = include_str!("../../../assets/themes/indigo.json");
const THEME_PINK_JSON: &str = include_str!("../../../assets/themes/pink.json");
const THEME_AMBER_JSON: &str = include_str!("../../../assets/themes/amber.json");
const THEME_DARK_JSON: &str = include_str!("../../../assets/themes/dark.json");
const THEME_LIGHT_JSON: &str = include_str!("../../../assets/themes/light.json");

static ICON_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();
static MASCOT_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();
static THEME_PREVIEW_COLORS: [OnceLock<(Hsla, Hsla, Hsla)>; 6] = [
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
    OnceLock::new(),
];

/// Returns the static embedded brand icon PNG bytes.
pub fn nianova_icon_png() -> &'static [u8] {
    NIANOVA_ICON_PNG
}

/// Returns the static embedded mascot PNG bytes.
pub fn nianova_mascot_png() -> &'static [u8] {
    NIANOVA_MASCOT_PNG
}

/// Converts PNG bytes into a GPUI [`ImageSource`].
pub fn image_source_from_png_bytes(bytes: &[u8]) -> ImageSource {
    ImageSource::Image(Arc::new(Image::from_bytes(
        ImageFormat::Png,
        bytes.to_vec(),
    )))
}

/// Byte-backed images are keyed by content across windows, even for distinct Arcs.
pub(crate) fn claim_image(source: &ImageSource, cx: &mut App) {
    if let ImageSource::Image(image) = source {
        image.claim_asset(cx);
    }
}

pub(crate) fn release_image(source: &ImageSource, cx: &mut App) {
    match source {
        ImageSource::Image(image) => Arc::clone(image).release_asset(cx),
        _ => source.remove_asset(cx),
    }
}

/// Returns a cached GPUI [`ImageSource`] for the static brand icon.
pub fn nianova_icon_source() -> ImageSource {
    let img = ICON_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            NIANOVA_ICON_PNG.to_vec(),
        ))
    });
    ImageSource::Image(Arc::clone(img))
}

/// Returns a cached GPUI [`ImageSource`] for the static mascot image.
pub fn nianova_mascot_source() -> ImageSource {
    let img = MASCOT_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            NIANOVA_MASCOT_PNG.to_vec(),
        ))
    });
    ImageSource::Image(Arc::clone(img))
}

/// Returns the embedded standalone `ThemeConfig` JSON text for `theme_id`.
pub fn theme_json(theme_id: ThemeId) -> &'static str {
    match theme_id {
        ThemeId::Teal => THEME_TEAL_JSON,
        ThemeId::Indigo => THEME_INDIGO_JSON,
        ThemeId::Pink => THEME_PINK_JSON,
        ThemeId::Amber => THEME_AMBER_JSON,
        ThemeId::Dark => THEME_DARK_JSON,
        ThemeId::Light => THEME_LIGHT_JSON,
    }
}

/// Deserializes the standalone Material 3 [`ThemeConfig`] JSON for `theme_id`.
///
/// Uses `serde_json::from_str` directly rather than `ThemeRegistry::load_themes_from_str`
/// (which expects a multi-theme `ThemeSet` wrapper).
pub fn load_theme_config(theme_id: ThemeId) -> Result<ThemeConfig> {
    serde_json::from_str(theme_json(theme_id))
        .with_context(|| format!("failed to parse theme config {}", theme_id.file_name()))
}

/// Installs `theme_id` along with custom typography into GPUI Component's global [`Theme`]
/// and refreshes all windows.
pub fn apply_theme_with_typography(
    theme_id: ThemeId,
    font_family: Option<&str>,
    font_size_px: f32,
    cx: &mut App,
) -> Result<()> {
    let config = Rc::new(load_theme_config(theme_id)?);
    let requested_family: SharedString = font_family
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".SystemUIFont")
        .to_owned()
        .into();
    let clamped_px = font_size_px.clamp(10.0, 32.0);
    Theme::update(cx, |theme| {
        theme.apply_config(&config);
        // apply_config retains the previous code palette when highlight is omitted.
        if config.highlight.is_none() {
            theme.highlight_theme = if config.mode.is_dark() {
                HighlightTheme::default_dark()
            } else {
                HighlightTheme::default_light()
            };
        }
        theme.font_size = px(clamped_px);
        theme.font_family = requested_family;
    });
    cx.refresh_windows();
    Ok(())
}

/// Installs `theme_id` with default typography into GPUI Component's global [`Theme`]
/// and refreshes all windows.
pub fn apply_theme(theme_id: ThemeId, cx: &mut App) -> Result<()> {
    apply_theme_with_typography(theme_id, None, nianova_core::DEFAULT_FONT_SIZE as f32, cx)
}

/// Returns cached `(background, primary, secondary)` preview swatch colors for `theme_id`.
pub fn theme_preview_colors(theme_id: ThemeId) -> (Hsla, Hsla, Hsla) {
    let slot = match theme_id {
        ThemeId::Teal => 0,
        ThemeId::Indigo => 1,
        ThemeId::Pink => 2,
        ThemeId::Amber => 3,
        ThemeId::Dark => 4,
        ThemeId::Light => 5,
    };
    *THEME_PREVIEW_COLORS[slot].get_or_init(|| {
        let Ok(cfg) = load_theme_config(theme_id) else {
            return (
                rgb(0xF5F5F5).into(),
                rgb(0x175E60).into(),
                rgb(0xE8ECEC).into(),
            );
        };
        let bg = cfg
            .colors
            .background
            .as_deref()
            .and_then(parse_hex_rgb)
            .unwrap_or_else(|| rgb(0xF5F5F5).into());
        let primary = cfg
            .colors
            .primary
            .as_deref()
            .and_then(parse_hex_rgb)
            .unwrap_or_else(|| rgb(0x175E60).into());
        let secondary = cfg
            .colors
            .secondary
            .as_deref()
            .and_then(parse_hex_rgb)
            .unwrap_or_else(|| rgb(0xE8ECEC).into());
        (bg, primary, secondary)
    })
}

fn parse_hex_rgb(raw: &str) -> Option<Hsla> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() < 6 {
        return None;
    }
    let val = u32::from_str_radix(&hex[..6], 16).ok()?;
    Some(rgb(val).into())
}
