use crate::*;
use gpui_kit::{Keystroke, Modifiers};
use nianlai_ext_sdk::{FileCategory, HotkeySpec};
use nianlai_index::ExclusionRuleKind;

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
