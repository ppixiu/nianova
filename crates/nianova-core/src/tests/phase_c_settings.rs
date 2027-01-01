//! Phase C1 `IndexScopePreset` serde and legacy `load_optional` migration tests.

use nianova_store::AppStorage;
use serde_json::json;

use super::*;

fn write_raw_settings(storage: &dyn AppStorage, value: serde_json::Value) {
    let kv = storage.kv("core").expect("open core kv namespace");
    kv.set_json("app_settings", value).unwrap();
}

#[test]
fn index_scope_preset_legacy_json_with_roots_migrates_to_custom_only() {
    {
        let (dir, storage) = open_test_storage();
        let legacy = json!({
            "theme": "Teal",
            "index_roots": ["D:\\Work", "E:\\中文资料"],
            "auto_launch": true,
        });
        write_raw_settings(storage.as_ref(), legacy);

        let loaded = AppSettings::load_optional(storage.as_ref())
            .unwrap()
            .expect("saved legacy settings must load");
        assert_eq!(loaded.index_scope_preset, IndexScopePreset::CustomOnly);
        assert_eq!(
            loaded.index_roots,
            vec!["D:\\Work".to_string(), "E:\\中文资料".to_string()]
        );
        assert!(loaded.auto_launch);
        drop(dir);
    }
}

#[test]
fn index_scope_preset_legacy_json_without_roots_migrates_to_smart_all_local() {
    {
        let (_dir, storage) = open_test_storage();
        let legacy = json!({
            "index_roots": [],
        });
        write_raw_settings(storage.as_ref(), legacy);

        let loaded = AppSettings::load_optional(storage.as_ref())
            .unwrap()
            .expect("legacy settings with empty roots must load");
        assert_eq!(loaded.index_scope_preset, IndexScopePreset::SmartAllLocal);
        assert!(loaded.index_roots.is_empty());
    }

    // Missing KV entry entirely is first launch (None) and defaults to SmartAllLocal.
    let (_dir, fresh) = open_test_storage();
    assert!(
        AppSettings::load_optional(fresh.as_ref())
            .unwrap()
            .is_none(),
        "unwritten storage must return None from load_optional"
    );
    assert_eq!(
        AppSettings::load(fresh.as_ref())
            .unwrap()
            .index_scope_preset,
        IndexScopePreset::SmartAllLocal
    );
}

#[test]
fn index_scope_preset_explicit_field_is_not_overridden_by_legacy_migration() {
    let (_dir, storage) = open_test_storage();
    for preset in [
        IndexScopePreset::SmartAllLocal,
        IndexScopePreset::UserOnly,
        IndexScopePreset::CustomOnly,
    ] {
        let settings = AppSettings {
            index_scope_preset: preset,
            index_roots: vec![r"D:\KeptCustom".into()],
            ..AppSettings::default()
        };
        settings.save(storage.as_ref()).unwrap();
        let raw = storage
            .kv("core")
            .unwrap()
            .get_json("app_settings")
            .unwrap()
            .unwrap();
        assert!(
            raw.get("index_scope_preset").is_some(),
            "saved JSON must persist index_scope_preset"
        );
        let loaded = AppSettings::load_optional(storage.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded, settings,
            "explicit preset must round-trip unchanged"
        );
    }
}

#[test]
fn index_scope_preset_three_variants_strict_save_load_roundtrip() {
    let (_dir, storage) = open_test_storage();
    for preset in [
        IndexScopePreset::SmartAllLocal,
        IndexScopePreset::UserOnly,
        IndexScopePreset::CustomOnly,
    ] {
        let settings = AppSettings {
            index_scope_preset: preset,
            index_roots: vec![format!(r"D:\Scope\{}", preset_name(preset))],
            theme: ThemeId::Dark,
            font_size: 15,
            ..AppSettings::default()
        };
        settings.save(storage.as_ref()).unwrap();
        assert_eq!(
            serde_json::to_value(settings.index_scope_preset).unwrap(),
            storage
                .kv("core")
                .unwrap()
                .get_json("app_settings")
                .unwrap()
                .unwrap()["index_scope_preset"]
        );
        let loaded = AppSettings::load_optional(storage.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.index_scope_preset, preset);
        assert_eq!(loaded, settings);
        assert_eq!(AppSettings::load(storage.as_ref()).unwrap(), settings);
    }
}

fn preset_name(p: IndexScopePreset) -> &'static str {
    match p {
        IndexScopePreset::SmartAllLocal => "SmartAllLocal",
        IndexScopePreset::UserOnly => "UserOnly",
        IndexScopePreset::CustomOnly => "CustomOnly",
    }
}
