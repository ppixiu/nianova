//! Reusable Material 3 design layer built exclusively on top of `gpui-kit` official components.
//!
//! Host views and Phase 3 extensions / standalone plugin windows should import helpers from
//! `nianlai_ui::design::*` instead of hand-rolling raw `div()` cards, pills, chips, or empty
//! states, keeping all 6 Material 3 themes (Light and Dark) consistent.
//!
//! When external extension crates need these primitives without depending on `nianlai-ui`'s host
//! runtime, this module is intentionally kept free of host state so it can be extracted cleanly
//! into a standalone `crates/nianlai-design` crate.

pub mod m3;

pub use m3::*;
