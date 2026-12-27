//! Style-agnostic design tokens driving geometry and surface policy for semantic components.
//!
//! Color tokens always come from `gpui_kit::component::ActiveTheme::theme(cx)` so any
//! [`DesignPreset`] composes orthogonally with all Light and Dark color themes.

use std::time::Duration;

use gpui_kit::{App, Global};

/// Ultra-subtle cue / badge reveal (selection size badge, inline micro-status).
pub const MOTION_INSTANT_MS: u64 = 100;
/// Menu pop-up, search result transition, secondary toolbar, feedback banner.
pub const MOTION_FAST_MS: u64 = 120;
/// Popup entrance, clipboard detail expansion, tab transition, preview update.
pub const MOTION_NORMAL_MS: u64 = 150;
/// Quick search ↔ full search physical window bounds expansion / collapse.
pub const MOTION_EXPAND_MS: u64 = 280;
/// Index scanning status dot breathing period (only runs while scanning).
pub const MOTION_PULSE_MS: u64 = 1200;

/// Duration form of [`MOTION_INSTANT_MS`].
pub const MOTION_INSTANT: Duration = Duration::from_millis(MOTION_INSTANT_MS);
/// Duration form of [`MOTION_FAST_MS`].
pub const MOTION_FAST: Duration = Duration::from_millis(MOTION_FAST_MS);
/// Duration form of [`MOTION_NORMAL_MS`].
pub const MOTION_NORMAL: Duration = Duration::from_millis(MOTION_NORMAL_MS);
/// Duration form of [`MOTION_EXPAND_MS`].
pub const MOTION_EXPAND: Duration = Duration::from_millis(MOTION_EXPAND_MS);
/// Duration form of [`MOTION_PULSE_MS`].
pub const MOTION_PULSE: Duration = Duration::from_millis(MOTION_PULSE_MS);

/// Visual surface policy for card containers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardSurface {
    /// Tonal filled surface (`GroupBox::fill()`).
    Filled,
    /// Bordered surface (`GroupBox::outline()`).
    Outlined,
}

/// Named visual design presets.
///
/// [`DesignPreset::Material3`] is the default preset. Future presets (e.g. Fluent, Compact,
/// Classic) can be added here without changing semantic component call sites.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DesignPreset {
    #[default]
    Material3,
}

/// Geometry and surface policy tokens shared by all semantic component factories.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesignTokens {
    pub preset: DesignPreset,
    pub card_radius: f32,
    pub button_radius: f32,
    pub input_radius: f32,
    pub chip_radius: f32,
    pub nav_item_radius: f32,
    /// Native window corner radius in logical DIP (`8.0` matches Windows 11 `DWMWCP_ROUND`).
    pub window_radius: f32,
    pub card_variant: CardSurface,
    pub card_shadow: bool,
    pub card_padding: f32,
    pub card_gap: f32,
    pub accent_tint_opacity: f32,
    pub selected_tint_opacity: f32,
}

impl Global for DesignTokens {}

impl Default for DesignTokens {
    fn default() -> Self {
        Self::material3()
    }
}

impl DesignTokens {
    /// Returns the default Material 3 token configuration.
    pub const fn material3() -> Self {
        Self {
            preset: DesignPreset::Material3,
            card_radius: 16.0,
            button_radius: 9999.0,
            input_radius: 12.0,
            chip_radius: 9999.0,
            nav_item_radius: 9999.0,
            window_radius: 8.0,
            card_variant: CardSurface::Filled,
            card_shadow: false,
            card_padding: 16.0,
            card_gap: 12.0,
            accent_tint_opacity: 0.14,
            selected_tint_opacity: 0.16,
        }
    }

    /// Resolves tokens for the specified [`DesignPreset`].
    pub const fn from_preset(preset: DesignPreset) -> Self {
        match preset {
            DesignPreset::Material3 => Self::material3(),
        }
    }
}

/// Initializes the global design style preset on `cx`.
pub fn init_design_style(preset: DesignPreset, cx: &mut App) {
    cx.set_global(DesignTokens::from_preset(preset));
}

/// Updates the global design style preset on `cx` and refreshes open windows.
pub fn set_design_style(preset: DesignPreset, cx: &mut App) {
    cx.set_global(DesignTokens::from_preset(preset));
    cx.refresh_windows();
}

/// Reads the active [`DesignTokens`] from `cx`, defaulting to [`DesignTokens::material3()`]
/// if [`init_design_style`] has not been called (for example in isolated unit tests).
pub fn design_tokens(cx: &App) -> DesignTokens {
    cx.try_global::<DesignTokens>()
        .copied()
        .unwrap_or_else(DesignTokens::material3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material3_defaults_and_preset_lookup_match() {
        let tokens = DesignTokens::material3();
        assert_eq!(tokens, DesignTokens::default());
        assert_eq!(tokens, DesignTokens::from_preset(DesignPreset::Material3));
        assert_eq!(tokens.preset, DesignPreset::Material3);
        assert_eq!(tokens.card_variant, CardSurface::Filled);
        assert!(!tokens.card_shadow);
        assert_eq!(tokens.card_radius, 16.0);
        assert_eq!(tokens.button_radius, 9999.0);
        assert_eq!(tokens.input_radius, 12.0);
        assert_eq!(tokens.chip_radius, 9999.0);
        assert_eq!(tokens.nav_item_radius, 9999.0);
        assert_eq!(tokens.card_padding, 16.0);
        assert_eq!(tokens.card_gap, 12.0);
        assert!(tokens.accent_tint_opacity > 0.0 && tokens.accent_tint_opacity < 1.0);
        assert!(tokens.selected_tint_opacity > 0.0 && tokens.selected_tint_opacity < 1.0);
    }

    #[test]
    fn window_radius_and_motion_tokens_match_spec() {
        assert_eq!(DesignTokens::default().window_radius, 8.0);
        assert_eq!(DesignTokens::material3().window_radius, 8.0);
        assert_eq!(
            DesignTokens::from_preset(DesignPreset::Material3).window_radius,
            8.0
        );

        assert_eq!(MOTION_INSTANT_MS, 100);
        assert_eq!(MOTION_FAST_MS, 120);
        assert_eq!(MOTION_NORMAL_MS, 150);
        assert_eq!(MOTION_EXPAND_MS, 280);
        assert_eq!(MOTION_PULSE_MS, 1200);

        assert_eq!(MOTION_INSTANT, Duration::from_millis(MOTION_INSTANT_MS));
        assert_eq!(MOTION_FAST, Duration::from_millis(MOTION_FAST_MS));
        assert_eq!(MOTION_NORMAL, Duration::from_millis(MOTION_NORMAL_MS));
        assert_eq!(MOTION_EXPAND, Duration::from_millis(MOTION_EXPAND_MS));
        assert_eq!(MOTION_PULSE, Duration::from_millis(MOTION_PULSE_MS));
    }
}
