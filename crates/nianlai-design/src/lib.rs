//! Standalone style-agnostic design system built exclusively on top of `gpui-kit` widgets.
//!
//! Host views and plugin UIs (custom settings panels, rich preview widgets, standalone plugin
//! windows) import semantic primitives from `nianlai_design::*` (also re-exported as
//! `nianlai_ui_sdk::design::*`) so every module stays visually consistent across all Light and
//! Dark color themes and future [`DesignPreset`] styles without coupling to `nianlai-ui`.

pub mod components;
pub mod tokens;

pub use components::*;
pub use tokens::*;
