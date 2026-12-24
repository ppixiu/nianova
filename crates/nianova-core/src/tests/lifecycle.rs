use super::*;

#[test]
fn enable_disable_reenable_idempotency_across_all_seven_registries() {
    let (_dir, storage) = open_test_storage();
    let events = EventBus::new();
    let event_log = Arc::new(Mutex::new(Vec::new()));
    let log_clone = event_log.clone();
    events.subscribe(move |evt| log_clone.lock().push(evt.clone()));

    let mut mgr = ExtensionManager::new(storage, events);
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_CONTEXT_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::AdvancedContextMenu),
    }))
    .unwrap();
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_PREVIEW_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::PreviewPanel),
    }))
    .unwrap();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let deactivate_count = Arc::new(AtomicUsize::new(0));
    mgr.register(Box::new(FullContractExtension {
        manifest: make_manifest("official.sample", ExtensionKind::OfficialExtension),
        hotkey: HotkeySpec::parse("Alt+S").unwrap(),
        calls: calls.clone(),
        deactivate_count: deactivate_count.clone(),
    }))
    .unwrap();

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let img = sample_image_entry();

    let assert_active = |m: &ExtensionManager| {
        assert!(m.is_enabled("official.sample"));
        assert_eq!(m.hotkeys().list().len(), 1);
        assert_eq!(m.search_providers().len(), 1);
        let (_, adv) = m.context_actions_for(&img);
        assert_eq!(adv.len(), 1);
        assert_eq!(
            m.preview_for(&img).unwrap(),
            Some(PreviewContent::Markdown(
                "preview from official.sample".into()
            ))
        );
        assert_eq!(m.tray_entries().len(), 1);
        assert_eq!(m.settings_schemas().len(), 1);
    };

    assert_active(&mgr);
    mgr.execute_command("official.sample.run", Some("first"))
        .unwrap();
    assert_eq!(*calls.lock(), vec![Some("first".to_string())]);
    let queued = mgr.prepare_command("official.sample.run").unwrap();

    // Disable clears all 7 contribution registries and releases hotkey
    mgr.set_enabled("official.sample", false).unwrap();
    assert_eq!(deactivate_count.load(Ordering::SeqCst), 1);
    assert!(!mgr.is_enabled("official.sample"));
    assert!(matches!(
        mgr.execute_command("official.sample.run", None),
        Err(NianovaError::NotFound(_))
    ));
    assert!(mgr.hotkeys().list().is_empty());
    assert!(mgr.search_providers().is_empty());
    assert!(mgr.context_actions_for(&img).1.is_empty());
    assert_eq!(mgr.preview_for(&img).unwrap(), None);
    assert!(mgr.tray_entries().is_empty());
    assert!(mgr.settings_schemas().is_empty());

    // Repeated disable is idempotent
    mgr.set_enabled("official.sample", false).unwrap();
    assert_eq!(deactivate_count.load(Ordering::SeqCst), 1);

    // Re-enable restores all 7 registries with zero duplicates
    mgr.set_enabled("official.sample", true).unwrap();
    assert_active(&mgr);
    assert!(matches!(
        queued(Some("stale")),
        Err(NianovaError::PermissionDenied(_))
    ));
    let fresh = mgr.prepare_command("official.sample.run").unwrap();
    fresh(Some("second")).unwrap();
    assert_eq!(
        *calls.lock(),
        vec![Some("first".to_string()), Some("second".to_string())]
    );

    // Repeated enable is idempotent
    mgr.set_enabled("official.sample", true).unwrap();
    assert_active(&mgr);

    // Check events emitted
    let emitted = event_log.lock();
    assert!(emitted.contains(&CoreEvent::ExtensionsChanged));
    assert!(emitted.contains(&CoreEvent::CommandExecuted {
        command_id: "official.sample.run".into()
    }));
}

#[test]
fn core_cannot_be_disabled_even_if_in_disabled_set() {
    let (_dir, storage) = open_test_storage();
    let events = EventBus::new();
    let executed = Arc::new(Mutex::new(Vec::new()));
    let executed_clone = executed.clone();
    let core = CoreExtension::with_handler(Arc::new(move |cmd, payload| {
        executed_clone
            .lock()
            .push((cmd.to_string(), payload.map(str::to_string)));
        Ok(())
    }));

    let mut mgr = ExtensionManager::new(storage, events);
    mgr.register(Box::new(core)).unwrap();

    let mut disabled = BTreeSet::new();
    disabled.insert(EXT_CORE_ID.to_string());
    mgr.activate_all(&disabled, &BTreeMap::new());

    assert!(mgr.is_enabled(EXT_CORE_ID));
    assert_eq!(mgr.hotkeys().list().len(), 1);
    assert_eq!(mgr.hotkeys().list()[0].id, CMD_SEARCH_TOGGLE);
    assert_eq!(mgr.hotkeys().list()[0].current.display(), "Alt+Space");

    assert!(matches!(
        mgr.set_enabled(EXT_CORE_ID, false),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(mgr.is_enabled(EXT_CORE_ID));

    let (core_actions, adv_actions) = mgr.context_actions_for(&sample_text_entry());
    assert_eq!(core_actions.len(), 5);
    assert!(adv_actions.is_empty());

    mgr.execute_command(CMD_FILE_OPEN, Some("C:\\a.txt"))
        .unwrap();
    assert_eq!(
        *executed.lock(),
        vec![(CMD_FILE_OPEN.to_string(), Some("C:\\a.txt".to_string()))]
    );
}

#[test]
fn rejects_incompatible_api_version_and_duplicate_extension_id() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());

    let mut bad = make_manifest("third.bad", ExtensionKind::ThirdParty);
    bad.api_version = EXT_API_VERSION + 9;
    assert!(matches!(
        mgr.register(Box::new(GateExtension {
            manifest: bad,
            capability: None,
        })),
        Err(NianovaError::IncompatibleApiVersion {
            expected: EXT_API_VERSION,
            actual,
        }) if actual == EXT_API_VERSION + 9
    ));

    let good = make_manifest("official.dup", ExtensionKind::OfficialFeature);
    mgr.register(Box::new(GateExtension {
        manifest: good.clone(),
        capability: None,
    }))
    .unwrap();
    assert!(matches!(
        mgr.register(Box::new(GateExtension {
            manifest: good,
            capability: None,
        })),
        Err(NianovaError::AlreadyRegistered(_))
    ));
}

#[test]
fn partial_activate_failure_rolls_back_all_contributions() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_CONTEXT_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::AdvancedContextMenu),
    }))
    .unwrap();
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_PREVIEW_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::PreviewPanel),
    }))
    .unwrap();

    let should_fail = Arc::new(AtomicBool::new(true));
    mgr.register(Box::new(FailingActivationExtension {
        manifest: make_manifest("official.flaky", ExtensionKind::OfficialExtension),
        should_fail: should_fail.clone(),
    }))
    .unwrap();

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let txt = sample_text_entry();

    let status = mgr
        .list_statuses()
        .into_iter()
        .find(|s| s.manifest.id == "official.flaky")
        .unwrap();
    assert!(status.enabled);
    assert!(!status.active);
    assert!(status.last_error.as_deref().unwrap().contains("boom"));

    // Zero leaked contributions across all 7 registries
    assert!(matches!(
        mgr.execute_command("official.flaky.cmd", None),
        Err(NianovaError::NotFound(_))
    ));
    assert!(mgr.hotkeys().list().is_empty());
    assert!(mgr.search_providers().is_empty());
    assert!(mgr.context_actions_for(&txt).1.is_empty());
    assert_eq!(mgr.preview_for(&txt).unwrap(), None);
    assert!(mgr.tray_entries().is_empty());
    assert!(mgr.settings_schemas().is_empty());

    // Subsequent retry succeeds cleanly after clearing failure
    should_fail.store(false, Ordering::SeqCst);
    mgr.set_enabled("official.flaky", false).unwrap();
    mgr.set_enabled("official.flaky", true).unwrap();
    assert_eq!(mgr.hotkeys().list().len(), 1);
    assert_eq!(mgr.search_providers().len(), 1);
    assert_eq!(mgr.context_actions_for(&txt).1.len(), 1);
    assert_eq!(
        mgr.preview_for(&txt).unwrap(),
        Some(PreviewContent::MetadataOnly)
    );
    assert_eq!(mgr.tray_entries().len(), 1);
    assert_eq!(mgr.settings_schemas().len(), 1);
}

#[test]
fn cross_extension_context_menu_and_preview_independence() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(CoreExtension::new())).unwrap();
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_CONTEXT_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::AdvancedContextMenu),
    }))
    .unwrap();
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_PREVIEW_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::PreviewPanel),
    }))
    .unwrap();

    mgr.register(Box::new(FullContractExtension {
        manifest: make_manifest("official.capture", ExtensionKind::OfficialExtension),
        hotkey: HotkeySpec::parse("Alt+A").unwrap(),
        calls: Arc::new(Mutex::new(Vec::new())),
        deactivate_count: Arc::new(AtomicUsize::new(0)),
    }))
    .unwrap();
    mgr.register(Box::new(FullContractExtension {
        manifest: make_manifest("official.clipboard", ExtensionKind::OfficialExtension),
        hotkey: HotkeySpec::parse("Alt+V").unwrap(),
        calls: Arc::new(Mutex::new(Vec::new())),
        deactivate_count: Arc::new(AtomicUsize::new(0)),
    }))
    .unwrap();

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let img = sample_image_entry();
    let txt = sample_text_entry();

    let (core, adv) = mgr.context_actions_for(&img);
    assert_eq!(core.len(), 5);
    assert_eq!(adv.len(), 2);
    assert!(mgr.context_actions_for(&txt).1.is_empty());
    assert!(mgr.preview_for(&img).unwrap().is_some());

    // Disable one contributing extension: only its item disappears
    mgr.set_enabled("official.clipboard", false).unwrap();
    let (core, adv) = mgr.context_actions_for(&img);
    assert_eq!(core.len(), 5);
    assert_eq!(adv.len(), 1);
    assert_eq!(adv[0].source_name, "official.capture");

    // Disable context-menu gate: all Advanced actions hide, Core & preview stay
    mgr.set_enabled(TEST_CONTEXT_GATE_ID, false).unwrap();
    let (core, adv) = mgr.context_actions_for(&img);
    assert_eq!(core.len(), 5);
    assert!(adv.is_empty());
    assert!(mgr.preview_for(&img).unwrap().is_some());

    // Re-enable context-menu, disable preview: Advanced returns, preview becomes None
    mgr.set_enabled(TEST_CONTEXT_GATE_ID, true).unwrap();
    mgr.set_enabled(TEST_PREVIEW_GATE_ID, false).unwrap();
    assert_eq!(mgr.context_actions_for(&img).1.len(), 1);
    assert_eq!(mgr.preview_for(&img).unwrap(), None);
}

#[test]
fn search_providers_and_tray_entries_are_deterministically_sorted() {
    struct MultiContribExt;
    impl NianovaExtension for MultiContribExt {
        fn manifest(&self) -> &ExtensionManifest {
            static MANIFEST: std::sync::OnceLock<ExtensionManifest> = std::sync::OnceLock::new();
            MANIFEST.get_or_init(|| make_manifest("official.multi", ExtensionKind::OfficialFeature))
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            host.register_search_provider(Arc::new(DummySearchProvider {
                id: "official.low".into(),
                priority: 10,
            }))?;
            host.register_search_provider(Arc::new(DummySearchProvider {
                id: "official.high".into(),
                priority: 100,
            }))?;
            host.register_search_provider(Arc::new(DummySearchProvider {
                id: "official.tie_b".into(),
                priority: 50,
            }))?;
            host.register_search_provider(Arc::new(DummySearchProvider {
                id: "official.tie_a".into(),
                priority: 50,
            }))?;
            host.register_tray_entry(TrayEntryContribution {
                id: "official.tray_second".into(),
                command_id: "cmd.b".into(),
                label: "Second".into(),
                hotkey_hint: None,
                order: 20,
            })?;
            host.register_tray_entry(TrayEntryContribution {
                id: "official.tray_first".into(),
                command_id: "cmd.a".into(),
                label: "First".into(),
                hotkey_hint: None,
                order: 10,
            })?;
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(MultiContribExt)).unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let provider_ids: Vec<_> = mgr
        .search_providers()
        .into_iter()
        .map(|p| p.id().to_string())
        .collect();
    assert_eq!(
        provider_ids,
        vec![
            "official.high",
            "official.tie_a",
            "official.tie_b",
            "official.low"
        ]
    );

    let tray_ids: Vec<_> = mgr.tray_entries().into_iter().map(|t| t.id).collect();
    assert_eq!(
        tray_ids,
        vec!["official.tray_first", "official.tray_second"]
    );
}

#[test]
fn official_tray_entries_and_plugin_icon_png_contract() {
    struct TrayIconExtension {
        manifest: ExtensionManifest,
        tray_entry: Option<TrayEntryContribution>,
        icon_png: Option<&'static [u8]>,
    }

    impl NianovaExtension for TrayIconExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            if let Some(entry) = &self.tray_entry {
                host.register_tray_entry(entry.clone())?;
            }
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}

        fn icon_png(&self) -> Option<&[u8]> {
            self.icon_png
        }
    }

    const SAMPLE_ICON: &[u8] = b"\x89PNG\r\n\x1a\nfake";

    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());

    mgr.register(Box::new(TrayIconExtension {
        manifest: make_manifest("core.tray", ExtensionKind::Core),
        tray_entry: Some(TrayEntryContribution {
            id: "core.tray.b".into(),
            command_id: "core.tray.open".into(),
            label: "Core B".into(),
            hotkey_hint: None,
            order: 20,
        }),
        icon_png: None,
    }))
    .unwrap();
    mgr.register(Box::new(TrayIconExtension {
        manifest: make_manifest("official.feature-a", ExtensionKind::OfficialFeature),
        tray_entry: Some(TrayEntryContribution {
            id: "official.feature-a.tray".into(),
            command_id: "official.feature-a.open".into(),
            label: "Feature A".into(),
            hotkey_hint: Some("Alt+1".into()),
            order: 20,
        }),
        icon_png: Some(SAMPLE_ICON),
    }))
    .unwrap();
    mgr.register(Box::new(TrayIconExtension {
        manifest: make_manifest("official.feature-early", ExtensionKind::OfficialFeature),
        tray_entry: Some(TrayEntryContribution {
            id: "official.feature-early.tray".into(),
            command_id: "official.feature-early.open".into(),
            label: "Feature Early".into(),
            hotkey_hint: None,
            order: 10,
        }),
        icon_png: None,
    }))
    .unwrap();
    mgr.register(Box::new(TrayIconExtension {
        manifest: make_manifest("official.ext", ExtensionKind::OfficialExtension),
        tray_entry: Some(TrayEntryContribution {
            id: "official.ext.tray".into(),
            command_id: "official.ext.open".into(),
            label: "Official Ext".into(),
            hotkey_hint: None,
            order: 5,
        }),
        icon_png: None,
    }))
    .unwrap();
    mgr.register(Box::new(TrayIconExtension {
        manifest: make_manifest("third.party", ExtensionKind::ThirdParty),
        tray_entry: Some(TrayEntryContribution {
            id: "third.party.tray".into(),
            command_id: "third.party.open".into(),
            label: "Third Party".into(),
            hotkey_hint: None,
            order: 1,
        }),
        icon_png: None,
    }))
    .unwrap();

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    // Backward-compatible tray_entries() still exposes all registered entries.
    assert_eq!(mgr.tray_entries().len(), 5);

    // official_tray_entries() filters to active Core/OfficialFeature and sorts by (order, id).
    let official_ids: Vec<String> = mgr
        .official_tray_entries()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(
        official_ids,
        vec![
            "official.feature-early.tray",
            "core.tray.b",
            "official.feature-a.tray",
        ]
    );

    // Disabling an OfficialFeature removes its tray entry immediately.
    mgr.set_enabled("official.feature-a", false).unwrap();
    let after_disable_ids: Vec<String> = mgr
        .official_tray_entries()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(
        after_disable_ids,
        vec!["official.feature-early.tray", "core.tray.b"]
    );

    // plugin_icon_png() returns None by default/unknown and static bytes when overridden.
    assert_eq!(mgr.plugin_icon_png("core.tray"), None);
    assert_eq!(mgr.plugin_icon_png("missing.ext"), None);
    assert_eq!(
        mgr.plugin_icon_png("official.feature-a"),
        Some(SAMPLE_ICON.to_vec())
    );
}

#[test]
fn default_off_plugin_respects_persisted_opt_in_and_explicit_disable() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    let id = "official.optional";
    let mut manifest = make_manifest(id, ExtensionKind::OfficialExtension);
    manifest.default_enabled = false;
    mgr.register(Box::new(GateExtension {
        manifest,
        capability: None,
    }))
    .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(!mgr.is_active(id));
    let opt_in = BTreeSet::from([id.to_owned()]);
    mgr.activate_with_preferences(&opt_in, &BTreeSet::new(), &BTreeMap::new());
    assert!(mgr.is_active(id));
    mgr.activate_with_preferences(&opt_in, &opt_in, &BTreeMap::new());
    assert!(!mgr.is_active(id));
}
