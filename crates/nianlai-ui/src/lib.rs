//! gpui-kit UI host, themes, static brand assets, and Nianlai desktop views.

pub mod assets;
pub mod design;
pub mod format;
pub mod runtime;
pub mod search_window;
pub mod settings_window;
pub mod tray_popover;

pub use assets::{
    apply_theme, apply_theme_with_typography, image_source_from_png_bytes, load_theme_config,
    nianlai_icon_png, nianlai_icon_source, nianlai_mascot_png, nianlai_mascot_source, theme_json,
    theme_preview_colors,
};
pub use format::{
    exclusion_rule_kind_from_str, exclusion_rule_kind_label, exclusion_rule_kind_to_str,
    format_bytes, format_category_label, format_timestamp, is_valid_global_hotkey,
    keystroke_to_hotkey_spec, physical_to_logical_bounds, truncate_middle_path,
};
pub use runtime::{
    AppServices, SearchMode, SettingsTab, UiController, load_exclusion_config, run_smoke_sequence,
    seed_preset_exclusions_if_needed,
};

#[cfg(test)]
mod tests {
    use gpui_kit::component::{ThemeConfig, ThemeMode};
    use gpui_kit::{Keystroke, Modifiers};
    use nianlai_core::ThemeId;
    use nianlai_ext_sdk::{FileCategory, HotkeySpec};
    use nianlai_index::ExclusionRuleKind;
    use serde_json::Value;

    use super::*;

    const THEMES: [(&str, &str, ThemeMode, bool); 6] = [
        (
            "teal.json",
            include_str!("../../../assets/themes/teal.json"),
            ThemeMode::Light,
            true,
        ),
        (
            "indigo.json",
            include_str!("../../../assets/themes/indigo.json"),
            ThemeMode::Light,
            false,
        ),
        (
            "pink.json",
            include_str!("../../../assets/themes/pink.json"),
            ThemeMode::Light,
            false,
        ),
        (
            "amber.json",
            include_str!("../../../assets/themes/amber.json"),
            ThemeMode::Light,
            false,
        ),
        (
            "dark.json",
            include_str!("../../../assets/themes/dark.json"),
            ThemeMode::Dark,
            true,
        ),
        (
            "light.json",
            include_str!("../../../assets/themes/light.json"),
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
            assert_eq!(config.is_default, expected_default, "{file} default mismatch");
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
    fn truncate_middle_path_preserves_head_tail_and_unicode() {
        assert_eq!(truncate_middle_path("short.txt", 20), "short.txt");
        assert_eq!(truncate_middle_path("exact", 5), "exact");
        assert_eq!(truncate_middle_path("abcdef", 0), "");
        assert_eq!(truncate_middle_path("abcdef", 1), "…");
        assert_eq!(truncate_middle_path("abcdef", 2), "…f");
        assert_eq!(truncate_middle_path("abcdef", 3), "a…f");

        let cjk = r"D:\工作\项目复盘\季度汇报材料\2026Q4\最终版报告.docx";
        let truncated = truncate_middle_path(cjk, 16);
        assert_eq!(truncated.chars().count(), 16);
        assert!(truncated.starts_with(r"D:\工作"));
        assert!(truncated.ends_with(".docx"));
        assert!(truncated.contains('…'));
    }

    #[test]
    fn format_bytes_units_and_edges() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn format_timestamp_normalizes_seconds_and_millis() {
        assert_eq!(format_timestamp(0), "—");
        assert_eq!(format_timestamp(-42), "—");
        let secs_fmt = format_timestamp(1_700_000_000);
        let millis_fmt = format_timestamp(1_700_000_000_000);
        assert_eq!(secs_fmt, millis_fmt);
        assert_eq!(secs_fmt.len(), 16);
        assert_eq!(&secs_fmt[4..5], "-");
        assert_eq!(&secs_fmt[7..8], "-");
        assert_eq!(&secs_fmt[10..11], " ");
        assert_eq!(&secs_fmt[13..14], ":");
    }

    #[test]
    fn keystroke_to_hotkey_spec_ignores_bare_modifiers_and_normalizes() {
        let bare = |k: &str| Keystroke {
            modifiers: Modifiers::default(),
            key: k.to_owned(),
            key_char: None,
        };
        for m in ["control", "alt", "shift", "super", "meta", "win", ""] {
            assert_eq!(keystroke_to_hotkey_spec(&bare(m)), None, "key={m:?}");
        }

        let alt_space = Keystroke {
            modifiers: Modifiers {
                alt: true,
                ..Default::default()
            },
            key: "space".to_owned(),
            key_char: Some(" ".to_owned()),
        };
        assert_eq!(
            keystroke_to_hotkey_spec(&alt_space),
            Some(HotkeySpec::parse("Alt+Space").unwrap())
        );

        let ctrl_shift_k = Keystroke {
            modifiers: Modifiers {
                control: true,
                shift: true,
                ..Default::default()
            },
            key: "k".to_owned(),
            key_char: None,
        };
        assert_eq!(
            keystroke_to_hotkey_spec(&ctrl_shift_k).map(|h| h.display()),
            Some("Ctrl+Shift+K".to_owned())
        );

        let f5 = bare("f5");
        assert_eq!(
            keystroke_to_hotkey_spec(&f5).map(|h| h.display()),
            Some("F5".to_owned())
        );

        assert_eq!(
            keystroke_to_hotkey_spec(&bare("return")).map(|h| h.display()),
            Some("Enter".to_owned())
        );
        assert_eq!(
            keystroke_to_hotkey_spec(&bare("esc")).map(|h| h.display()),
            Some("Escape".to_owned())
        );
        assert_eq!(
            keystroke_to_hotkey_spec(&bare("9")).map(|h| h.display()),
            Some("9".to_owned())
        );
    }

    #[test]
    fn category_and_exclusion_kind_helpers() {
        assert_eq!(format_category_label(FileCategory::Document), "文档");
        assert_eq!(format_category_label(FileCategory::Code), "代码");
        for kind in [
            ExclusionRuleKind::Directory,
            ExclusionRuleKind::GlobPattern,
            ExclusionRuleKind::Extension,
        ] {
            let s = exclusion_rule_kind_to_str(kind);
            assert_eq!(exclusion_rule_kind_from_str(s), kind);
            assert!(!exclusion_rule_kind_label(kind).is_empty());
        }
        assert_eq!(
            exclusion_rule_kind_from_str("Directory"),
            ExclusionRuleKind::Directory
        );
        assert_eq!(
            exclusion_rule_kind_from_str("Extension"),
            ExclusionRuleKind::Extension
        );
    }

    #[test]
    fn is_valid_global_hotkey_requires_modifier_or_function_key() {
        for bare in ["A", "Space", "Enter", "Escape", "9", "F0", "F25"] {
            let spec = HotkeySpec::parse(bare).unwrap();
            assert!(!is_valid_global_hotkey(&spec), "{bare} must be rejected");
        }
        for valid in [
            "Ctrl+K",
            "Alt+Space",
            "Shift+A",
            "Meta+E",
            "F1",
            "F12",
            "F24",
            "Ctrl+F5",
        ] {
            let spec = HotkeySpec::parse(valid).unwrap();
            assert!(is_valid_global_hotkey(&spec), "{valid} must be accepted");
        }
    }

    #[test]
    fn theme_preview_colors_is_stable_when_memoized() {
        for &theme_id in ThemeId::all() {
            let first = theme_preview_colors(theme_id);
            let second = theme_preview_colors(theme_id);
            assert_eq!(first, second, "memoized colors drifted for {theme_id:?}");
        }
    }

    #[test]
    fn select_display_id_matches_target_monitor_and_handles_overlap() {
        use gpui_kit::{Bounds, point, px, size};
        use runtime::select_display_id;

        let make_bounds = |x: f32, y: f32, w: f32, h: f32| Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        };

        let d1 = (1u32, make_bounds(0.0, 0.0, 1920.0, 1040.0), make_bounds(0.0, 0.0, 1920.0, 1080.0));
        let d2 = (2u32, make_bounds(1920.0, 0.0, 1920.0, 1040.0), make_bounds(1920.0, 0.0, 1920.0, 1080.0));
        assert_eq!(select_display_id(&[d1, d2], make_bounds(100.0, 100.0, 600.0, 400.0)), Some(1));
        assert_eq!(select_display_id(&[d1, d2], make_bounds(2200.0, 100.0, 600.0, 400.0)), Some(2));

        // Overlapping mixed-DPI logical ranges pick the display with the closer center.
        let m1 = (10u32, make_bounds(0.0, 0.0, 1920.0, 1040.0), make_bounds(0.0, 0.0, 1920.0, 1080.0));
        let m2 = (20u32, make_bounds(1280.0, 0.0, 1280.0, 680.0), make_bounds(1280.0, 0.0, 1280.0, 720.0));
        assert_eq!(select_display_id(&[m1, m2], make_bounds(1550.0, 200.0, 400.0, 200.0)), Some(20));
        assert_eq!(select_display_id(&[m1, m2], make_bounds(700.0, 200.0, 400.0, 200.0)), Some(10));

        // Outside all bounds picks closest display center; empty returns None.
        assert_eq!(select_display_id(&[d1, d2], make_bounds(5000.0, 200.0, 400.0, 200.0)), Some(2));
        assert_eq!(select_display_id::<u32>(&[], make_bounds(0.0, 0.0, 400.0, 200.0)), None);
    }

    #[test]
    fn build_font_options_orders_default_preferred_and_dedupes() {
        use settings_window::{SYSTEM_FONT_LABEL, build_font_options};

        let installed = vec![
            "".to_owned(),
            "   ".to_owned(),
            ".SystemUIFont".to_owned(),
            ".PingFang SC".to_owned(),
            "Zebra Sans".to_owned(),
            "arial".to_owned(),
            "Arial".to_owned(),
            "Segoe UI".to_owned(),
            "microsoft yahei ui".to_owned(),
            "Microsoft YaHei UI".to_owned(),
            "Consolas".to_owned(),
            "PingFang SC".to_owned(),
            SYSTEM_FONT_LABEL.to_owned(),
        ];

        let opts: Vec<String> = build_font_options(installed)
            .into_iter()
            .map(|s| s.to_string())
            .collect();

        assert_eq!(
            opts,
            vec![
                SYSTEM_FONT_LABEL,
                "microsoft yahei ui",
                "PingFang SC",
                "Segoe UI",
                "arial",
                "Consolas",
                "Zebra Sans",
            ]
        );
    }

    #[test]
    fn compute_result_row_height_scales_monotonically_with_floor() {
        use search_window::compute_result_row_height;

        assert_eq!(compute_result_row_height(10.0), 58.0);
        assert_eq!(compute_result_row_height(14.0), 58.0);
        let at_16 = compute_result_row_height(16.0);
        let at_20 = compute_result_row_height(20.0);
        let at_28 = compute_result_row_height(28.0);
        assert!(at_16 >= 58.0);
        assert!(at_20 > at_16);
        assert!(at_28 > at_20);
        assert_eq!(at_28, 116.0);
    }
}
