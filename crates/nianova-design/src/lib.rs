//! Standalone style-agnostic design system built exclusively on top of `gpui-kit` widgets.
//!
//! Host views and plugin UIs (custom settings panels, rich preview widgets, standalone plugin
//! windows) import semantic primitives from `nianova_design::*` (also re-exported as
//! `nianova_ui_sdk::design::*`) so every module stays visually consistent across all Light and
//! Dark color themes and future [`DesignPreset`] styles without coupling to `nianova-ui`.

pub mod components;
pub mod tokens;

pub use components::*;
pub use tokens::*;
