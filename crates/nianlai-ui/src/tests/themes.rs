use crate::*;
use gpui_kit::component::{ThemeConfig, ThemeMode};
use nianlai_core::ThemeId;
use serde_json::Value;

const THEMES: [(&str, &str, ThemeMode, bool); 6] = [
    (
        "teal.json",
        include_str!("../../../../assets/themes/teal.json"),
        ThemeMode::Light,
        true,
    ),
    (
        "indigo.json",
        include_str!("../../../../assets/themes/indigo.json"),
        ThemeMode::Light,
        false,
    ),
    (
        "pink.json",
        include_str!("../../../../assets/themes/pink.json"),
        ThemeMode::Light,
        false,
    ),
    (
        "amber.json",
        include_str!("../../../../assets/themes/amber.json"),
        ThemeMode::Light,
        false,
    ),
    (
        "dark.json",
        include_str!("../../../../assets/themes/dark.json"),
        ThemeMode::Dark,
        true,
    ),
    (
        "light.json",
        include_str!("../../../../assets/themes/light.json"),
        ThemeMode::Light,
        false,
    ),
];

#[test]
fn all_themes_deserialize_cleanly_into_theme_config() {
    for (file, raw_json, expected_mode, expected_default) in THEMES {
        let raw: Value = serde_json::from_str(raw_json).unwrap();
        let config: ThemeConfig = serde_json::from_str(raw_json)
            .unwrap_or_else(|err| panic!("{file} failed to deserialize: {err}"));

        assert_eq!(config.mode, expected_mode, "{file} mode mismatch");
        assert_eq!(
            config.is_default, expected_default,
            "{file} default mismatch"
        );
        assert!(!config.name.is_empty(), "{file} name must not be empty");

        let declared_colors = raw["colors"].as_object().expect("colors object");
        let parsed_colors = serde_json::to_value(&config.colors).unwrap();
        let parsed_colors = parsed_colors.as_object().expect("serialized colors object");

        let unknown: Vec<&str> = declared_colors
            .keys()
            .filter(|k| parsed_colors.get(k.as_str()).is_none_or(Value::is_null))
            .map(String::as_str)
            .collect();
        assert!(
            unknown.is_empty(),
            "{file} declares color keys not read by ThemeConfigColors: {unknown:?}"
        );
    }
}

#[test]
fn load_theme_config_and_embedded_pngs_are_valid() {
    for &theme_id in ThemeId::all() {
        let cfg = load_theme_config(theme_id).expect("theme should deserialize");
        assert_eq!(cfg.mode.is_dark(), theme_id.is_dark());
        assert!(!cfg.name.is_empty());
        let _ = theme_preview_colors(theme_id);
    }
    assert!(nianlai_icon_png().starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(nianlai_mascot_png().starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[test]
fn theme_preview_colors_is_stable_when_memoized() {
    for &theme_id in ThemeId::all() {
        let first = theme_preview_colors(theme_id);
        let second = theme_preview_colors(theme_id);
        assert_eq!(first, second, "memoized colors drifted for {theme_id:?}");
    }
}
