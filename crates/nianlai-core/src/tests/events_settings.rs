use super::*;

#[test]
fn scope_migration_respects_explicit_empty() {
    use crate::settings::{BuiltinScopeSettings, migrate_builtin_scopes};
    let mut legacy = AppSettings::default();
    assert!(migrate_builtin_scopes(&mut legacy, true));
    assert_eq!(
        legacy.builtin_scopes,
        Some(BuiltinScopeSettings {
            user_locations: false,
            installed_apps: true,
            system_tools: false,
            start_menu_only: true,
        })
    );
    assert!(!migrate_builtin_scopes(&mut legacy, true));
    let mut fresh = AppSettings::default();
    assert!(migrate_builtin_scopes(&mut fresh, false));
    assert_eq!(fresh.builtin_scopes, Some(BuiltinScopeSettings::enabled()));
    let mut old = AppSettings {
        index_roots: vec!["D:/Documents".into()],
        ..AppSettings::default()
    };
    assert!(migrate_builtin_scopes(&mut old, true));
    assert_eq!(old.index_roots, vec!["D:/Documents"]);
    assert!(!old.builtin_scopes.unwrap().user_locations);
}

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
