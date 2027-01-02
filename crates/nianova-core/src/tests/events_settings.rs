use super::*;

#[test]
fn event_bus_subscribe_publish_unsubscribe_and_reentrant_safety() {
    let bus = EventBus::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = received.clone();
    let bus_clone = bus.clone();

    let id = bus.subscribe(move |evt| {
        rec_clone.lock().push(evt.clone());
        // Re-entrant subscribe must not deadlock
        let tmp = bus_clone.subscribe(|_| {});
        bus_clone.unsubscribe(tmp);
    });

    bus.publish(&CoreEvent::ThemeChanged(ThemeId::Dark));
    assert_eq!(
        *received.lock(),
        vec![CoreEvent::ThemeChanged(ThemeId::Dark)]
    );

    assert!(bus.unsubscribe(id));
    assert!(!bus.unsubscribe(id));

    bus.publish(&CoreEvent::SettingsChanged);
    assert_eq!(received.lock().len(), 1);
}

#[test]
fn app_settings_animations_enabled_defaults_and_round_trip() {
    assert!(AppSettings::default().animations_enabled);

    for legacy_json in [
        "{}",
        r#"{"theme":"Dark"}"#,
        r#"{"theme":"Teal","font_size":18,"search_auto_clear_secs":30}"#,
    ] {
        let settings: AppSettings = serde_json::from_str(legacy_json).unwrap();
        assert!(
            settings.animations_enabled,
            "legacy JSON without animations_enabled should default to true: {legacy_json}"
        );
    }

    let dark: AppSettings = serde_json::from_str(r#"{"theme":"Dark"}"#).unwrap();
    assert_eq!(dark.theme, ThemeId::Dark);

    for enabled in [true, false] {
        let explicit_json = format!(r#"{{"animations_enabled":{enabled}}}"#);
        let from_explicit: AppSettings = serde_json::from_str(&explicit_json).unwrap();
        assert_eq!(from_explicit.animations_enabled, enabled);

        let settings = AppSettings {
            animations_enabled: enabled,
            ..AppSettings::default()
        };
        let encoded = serde_json::to_string(&settings).unwrap();
        let decoded: AppSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.animations_enabled, enabled);
        assert_eq!(decoded, settings);

        let (_dir, storage) = open_test_storage();
        settings.save(storage.as_ref()).unwrap();
        let loaded = AppSettings::load(storage.as_ref()).unwrap();
        assert_eq!(loaded.animations_enabled, enabled);
    }
}

#[test]
fn app_settings_round_trip_and_theme_metadata() {
    let (_dir, storage) = open_test_storage();

    assert!(
        AppSettings::load_optional(storage.as_ref())
            .unwrap()
            .is_none()
    );
    AppSettings::default().save(storage.as_ref()).unwrap();
    assert!(
        AppSettings::load_optional(storage.as_ref())
            .unwrap()
            .unwrap()
            .index_roots
            .is_empty()
    );
    let defaults = AppSettings::load(storage.as_ref()).unwrap();
    assert_eq!(defaults.theme, ThemeId::Teal);
    assert_eq!(defaults.quick_search_hotkey.display(), "Alt+Space");
    assert!(!defaults.exclude_hidden);
    assert!(defaults.exclude_system);
    assert_eq!(defaults.font_family, None);
    assert_eq!(defaults.font_size, DEFAULT_FONT_SIZE);
    assert_eq!(defaults.ui_scale_percent, DEFAULT_UI_SCALE_PERCENT);
    assert_eq!(defaults.effective_font_size_px(), 16.0);

    let mut custom = AppSettings {
        theme: ThemeId::Indigo,
        auto_launch: true,
        index_paused: true,
        index_roots: vec!["D:\\Work".into()],
        exclude_hidden: true,
        exclude_system: true,
        max_file_size_bytes: Some(50 * 1024 * 1024),
        quick_search_hotkey: HotkeySpec::parse("Ctrl+Space").unwrap(),
        font_family: Some("Microsoft YaHei UI".into()),
        font_size: 16,
        ui_scale_percent: 125,
        ..AppSettings::default()
    };
    assert_eq!(custom.effective_font_size_px(), 20.0);
    custom.hotkey_overrides.insert(
        "official.capture".into(),
        HotkeySpec::parse("Alt+A").unwrap(),
    );
    custom.disabled_extensions.insert("official.preview".into());

    custom.save(storage.as_ref()).unwrap();
    let loaded = AppSettings::load(storage.as_ref()).unwrap();
    assert_eq!(loaded, custom);

    // Clamping check
    let clamped = AppSettings {
        font_size: 4,
        ui_scale_percent: 300,
        ..AppSettings::default()
    };
    assert_eq!(clamped.effective_font_size_px(), 18.0);

    // Legacy JSON missing new fields falls back to defaults
    let legacy: AppSettings = serde_json::from_str(r#"{"theme":"Dark"}"#).unwrap();
    assert_eq!(legacy.theme, ThemeId::Dark);
    assert_eq!(legacy.font_family, None);
    assert_eq!(legacy.font_size, 16);
    assert_eq!(legacy.ui_scale_percent, 100);
    assert_eq!(legacy.context_menu_policy, ContextMenuPolicy::default());
    assert!(legacy.preview_routes.is_empty());
    assert_eq!(legacy.update, UpdateSettings::default());
    assert!(legacy.update.auto_check);
    assert!(!legacy.update.auto_download);
    assert_eq!(legacy.update.skipped_version, None);
    assert_eq!(legacy.update.last_checked_ts, None);

    // Round-trip populated update settings
    let with_update = AppSettings {
        update: UpdateSettings {
            auto_check: false,
            auto_download: true,
            skipped_version: Some("0.3.0".into()),
            last_checked_ts: Some(1_735_000_000),
        },
        ..AppSettings::default()
    };
    with_update.save(storage.as_ref()).unwrap();
    let loaded_update = AppSettings::load(storage.as_ref()).unwrap();
    assert_eq!(loaded_update.update, with_update.update);

    // Round-trip populated context_menu_policy and preview_routes
    let mut routed = AppSettings {
        context_menu_policy: ContextMenuPolicy {
            pinned_action_ids: vec!["official.a.pin".into()],
            sort_mode: ContextActionSort::Label,
        },
        ..AppSettings::default()
    };
    routed
        .preview_routes
        .insert("md".into(), "official.custom.md".into());
    routed.save(storage.as_ref()).unwrap();
    let routed_loaded = AppSettings::load(storage.as_ref()).unwrap();
    assert_eq!(
        routed_loaded.context_menu_policy,
        routed.context_menu_policy
    );
    assert_eq!(routed_loaded.preview_routes, routed.preview_routes);

    // Verify all 6 themes and metadata
    assert_eq!(ThemeId::all().len(), 6);
    assert_eq!(ThemeId::Teal.file_name(), "teal.json");
    assert_eq!(ThemeId::Teal.display_name(), "青绿");
    assert_eq!(ThemeId::Indigo.display_name(), "蓝紫");
    assert_eq!(ThemeId::Pink.display_name(), "樱粉");
    assert_eq!(ThemeId::Amber.display_name(), "琥珀");
    assert_eq!(ThemeId::Dark.display_name(), "深邃");
    assert_eq!(ThemeId::Light.display_name(), "浅色");
    assert!(ThemeId::Dark.is_dark());
    assert!(!ThemeId::Light.is_dark());
    assert!(!ThemeId::Teal.is_dark());

    // ExclusionRuleSetting serde round trip
    let rule = ExclusionRuleSetting {
        id: "r1".into(),
        kind: "glob".into(),
        pattern: "**/target".into(),
        enabled: true,
        source_pack: Some("rust".into()),
    };
    let json = serde_json::to_string(&rule).unwrap();
    let back: ExclusionRuleSetting = serde_json::from_str(&json).unwrap();
    assert_eq!(back, rule);
}

#[test]
fn discovery_legacy_scope_preserves_user_settings() {
    let legacy = serde_json::json!({
        "index_roots": ["D:/Work"],
        "index_paused": true,
        "index_root_bindings": { "D:/Work": {
            "volume_guid": "test-volume", "volume_serial": 11, "relative_path": "Work"
        } },
        "builtin_scopes": { "user_locations": false, "installed_apps": false,
            "system_tools": false, "start_menu_only": true }
    });
    let settings: AppSettings = serde_json::from_value(legacy).unwrap();
    assert_eq!(settings.index_roots, ["D:/Work"]);
    assert!(settings.index_paused);
    assert_eq!(
        settings.index_root_bindings["D:/Work"]
            .as_ref()
            .unwrap()
            .volume_serial,
        11
    );
    assert!(
        serde_json::to_value(settings)
            .unwrap()
            .get("builtin_scopes")
            .is_none()
    );
}

#[test]
fn search_auto_clear_secs_serde_defaults_and_round_trip() {
    let legacy: AppSettings = serde_json::from_str(r#"{"theme":"Dark"}"#).unwrap();
    assert_eq!(legacy.search_auto_clear_secs, Some(60));
    assert_eq!(AppSettings::default().search_auto_clear_secs, Some(60));

    let explicit_null: AppSettings =
        serde_json::from_str(r#"{"search_auto_clear_secs":null}"#).unwrap();
    assert_eq!(explicit_null.search_auto_clear_secs, None);

    for secs in [0u32, 300] {
        let mut settings = AppSettings {
            search_auto_clear_secs: Some(secs),
            ..AppSettings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let back: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.search_auto_clear_secs, Some(secs));
        settings.search_auto_clear_secs = None;
        let null_json = serde_json::to_string(&settings).unwrap();
        let null_back: AppSettings = serde_json::from_str(&null_json).unwrap();
        assert_eq!(null_back.search_auto_clear_secs, None);
    }
}

#[test]
fn legacy_index_scope_uses_roots_unless_a_preset_is_explicit() {
    let (_dir, storage) = open_test_storage();
    let kv = storage.kv("core").unwrap();
    for (value, expected) in [
        (
            serde_json::json!({"index_roots": [r"D:\Work"]}),
            crate::IndexScopePreset::CustomOnly,
        ),
        (
            serde_json::json!({"index_roots": []}),
            crate::IndexScopePreset::SmartAllLocal,
        ),
    ] {
        kv.set_json("app_settings", value).unwrap();
        let loaded = AppSettings::load_optional(storage.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.index_scope_preset, expected);
    }

    let explicit = AppSettings {
        index_scope_preset: crate::IndexScopePreset::UserOnly,
        index_roots: vec![r"D:\Work".into()],
        ..AppSettings::default()
    };
    explicit.save(storage.as_ref()).unwrap();
    assert_eq!(AppSettings::load(storage.as_ref()).unwrap(), explicit);
}
