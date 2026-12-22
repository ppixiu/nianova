use super::*;

#[test]
fn hotkey_manager_conflict_rollback_and_extension_release() {
    let mut hk = HotkeyManager::new();
    let alt_space = HotkeySpec::parse("Alt+Space").unwrap();
    let alt_a = HotkeySpec::parse("Alt+A").unwrap();
    let alt_b = HotkeySpec::parse("Alt+B").unwrap();

    hk.register_binding(HotkeyBinding {
        id: "core.toggle".into(),
        extension_id: EXT_CORE_ID.into(),
        command_id: CMD_SEARCH_TOGGLE.into(),
        label: "切换搜索".into(),
        current: alt_space.clone(),
        default: alt_space.clone(),
        os_id: None,
    })
    .unwrap();

    // Duplicate binding rejected regardless of key casing
    let err = hk.register_binding(HotkeyBinding {
        id: "ext.dup".into(),
        extension_id: "official.ext".into(),
        command_id: "official.ext.run".into(),
        label: "冲突命令".into(),
        current: HotkeySpec::parse("alt + space").unwrap(),
        default: HotkeySpec::parse("alt + space").unwrap(),
        os_id: None,
    });
    assert!(matches!(err, Err(NianlaiError::Conflict(msg)) if msg.contains("切换搜索")));

    hk.register_binding(HotkeyBinding {
        id: "ext.run".into(),
        extension_id: "official.ext".into(),
        command_id: "official.ext.run".into(),
        label: "运行扩展".into(),
        current: alt_a.clone(),
        default: alt_a.clone(),
        os_id: None,
    })
    .unwrap();

    let next_os_id = Arc::new(AtomicUsize::new(100));
    let unregistered = Arc::new(Mutex::new(Vec::new()));
    let failures = hk.sync_os_hotkeys(
        |_| Ok(next_os_id.fetch_add(1, Ordering::SeqCst) as u32),
        |id| unregistered.lock().push(id),
    );
    assert!(failures.is_empty());
    assert_eq!(
        hk.lookup_command_by_os_id(100),
        Some(("core.toggle".into(), CMD_SEARCH_TOGGLE.into()))
    );
    assert_eq!(
        hk.lookup_command_by_os_id(101),
        Some(("ext.run".into(), "official.ext.run".into()))
    );

    // Rebind conflict leaves original binding & OS ID intact
    assert!(matches!(
        hk.rebind(
            "ext.run",
            alt_space.clone(),
            |_| Ok(999),
            |id| unregistered.lock().push(id),
        ),
        Err(NianlaiError::Conflict(_))
    ));
    assert_eq!(
        hk.lookup_command_by_os_id(101),
        Some(("ext.run".into(), "official.ext.run".into()))
    );

    // Failed OS registration rolls back previous hotkey
    let attempt = AtomicUsize::new(0);
    let rollback_err = hk.rebind(
        "ext.run",
        alt_b.clone(),
        |spec| {
            let n = attempt.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                assert_eq!(*spec, alt_b);
                Err(NianlaiError::Platform("hotkey taken by OS".into()))
            } else {
                assert_eq!(*spec, alt_a);
                Ok(102)
            }
        },
        |id| unregistered.lock().push(id),
    );
    assert!(matches!(rollback_err, Err(NianlaiError::Platform(_))));
    assert_eq!(*unregistered.lock(), vec![101]);
    assert_eq!(hk.lookup_command_by_os_id(101), None);
    assert_eq!(
        hk.lookup_command_by_os_id(102),
        Some(("ext.run".into(), "official.ext.run".into()))
    );
    let ext_binding = hk.list().into_iter().find(|b| b.id == "ext.run").unwrap();
    assert_eq!(ext_binding.current, alt_a);
    assert_eq!(ext_binding.os_id, Some(102));

    // Disabling extension unregisters its OS ID and frees Alt+A for reuse
    hk.unregister_by_extension("official.ext", |id| unregistered.lock().push(id));
    assert_eq!(*unregistered.lock(), vec![101, 102]);
    assert_eq!(hk.lookup_command_by_os_id(102), None);
    assert_eq!(hk.check_conflict("new.owner", &alt_a), None);
}

#[test]
fn hotkey_manager_suspend_and_resume_restores_all_bindings() {
    let mut hk = HotkeyManager::new();
    let alt_space = HotkeySpec::parse("Alt+Space").unwrap();
    let alt_a = HotkeySpec::parse("Alt+A").unwrap();
    let alt_b = HotkeySpec::parse("Alt+B").unwrap();

    hk.register_binding(HotkeyBinding {
        id: "core.toggle".into(),
        extension_id: EXT_CORE_ID.into(),
        command_id: CMD_SEARCH_TOGGLE.into(),
        label: "切换搜索".into(),
        current: alt_space.clone(),
        default: alt_space.clone(),
        os_id: None,
    })
    .unwrap();
    hk.register_binding(HotkeyBinding {
        id: "ext.run".into(),
        extension_id: "official.ext".into(),
        command_id: "official.ext.run".into(),
        label: "运行扩展".into(),
        current: alt_a.clone(),
        default: alt_a.clone(),
        os_id: None,
    })
    .unwrap();

    let next_os_id = AtomicUsize::new(10);
    let failures = hk.sync_os_hotkeys(
        |_| Ok(next_os_id.fetch_add(1, Ordering::SeqCst) as u32),
        |_| {},
    );
    assert!(failures.is_empty());
    assert_eq!(
        hk.lookup_command_by_os_id(10),
        Some(("core.toggle".into(), CMD_SEARCH_TOGGLE.into()))
    );
    assert_eq!(
        hk.lookup_command_by_os_id(11),
        Some(("ext.run".into(), "official.ext.run".into()))
    );

    // Suspend clears OS IDs and lookups while retaining logical bindings.
    let mut suspended_ids = hk.suspend_os_hotkeys();
    suspended_ids.sort_unstable();
    assert_eq!(suspended_ids, vec![10, 11]);
    assert_eq!(hk.lookup_command_by_os_id(10), None);
    assert_eq!(hk.lookup_command_by_os_id(11), None);
    let suspended_list = hk.list();
    assert_eq!(suspended_list.len(), 2);
    assert!(suspended_list.iter().all(|b| b.os_id.is_none()));

    // Calling suspend again returns empty.
    assert!(hk.suspend_os_hotkeys().is_empty());

    // Conflict detection still works while suspended.
    assert_eq!(
        hk.check_conflict("new.owner", &alt_space),
        Some("切换搜索".into())
    );

    // Rebind failure while suspended leaves old binding intact with os_id == None
    // and does NOT call register_os to re-register the old spec.
    let register_calls = Mutex::new(Vec::new());
    let err = hk.rebind(
        "ext.run",
        alt_b.clone(),
        |spec| {
            register_calls.lock().push(spec.clone());
            Err(NianlaiError::Platform("hotkey busy".into()))
        },
        |_| panic!("unregister_os must not be called while suspended"),
    );
    assert!(matches!(err, Err(NianlaiError::Platform(_))));
    assert_eq!(*register_calls.lock(), vec![alt_b]);
    let ext_binding = hk.list().into_iter().find(|b| b.id == "ext.run").unwrap();
    assert_eq!(ext_binding.current, alt_a);
    assert_eq!(ext_binding.os_id, None);

    // Resume via sync_os_hotkeys assigns new OS IDs and restores lookups.
    let resume_failures = hk.sync_os_hotkeys(
        |_| Ok(next_os_id.fetch_add(1, Ordering::SeqCst) as u32),
        |_| {},
    );
    assert!(resume_failures.is_empty());
    assert_eq!(
        hk.lookup_command_by_os_id(12),
        Some(("core.toggle".into(), CMD_SEARCH_TOGGLE.into()))
    );
    assert_eq!(
        hk.lookup_command_by_os_id(13),
        Some(("ext.run".into(), "official.ext.run".into()))
    );
    assert!(hk.list().iter().all(|b| b.os_id.is_some()));
}

#[test]
fn hotkey_sync_collects_failures_and_drains_deferred_unregisters() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(CoreExtension::new())).unwrap();
    mgr.register(Box::new(FullContractExtension {
        manifest: make_manifest("official.hk", ExtensionKind::OfficialExtension),
        hotkey: HotkeySpec::parse("Alt+H").unwrap(),
        calls: Arc::new(Mutex::new(Vec::new())),
        deactivate_count: Arc::new(AtomicUsize::new(0)),
    }))
    .unwrap();

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let mut next_id = 1u32;
    let failures = mgr.hotkeys_mut().sync_os_hotkeys(
        |spec| {
            if spec.key == "H" {
                Err(NianlaiError::Platform("busy".into()))
            } else {
                let id = next_id;
                next_id += 1;
                Ok(id)
            }
        },
        |_| {},
    );
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, "official.hk.hotkey");

    // Now register Alt+H successfully, disable extension, and verify sync unregisters it
    let failures = mgr.hotkeys_mut().sync_os_hotkeys(|_| Ok(77), |_| {});
    assert!(failures.is_empty());
    assert!(mgr.hotkeys().lookup_command_by_os_id(77).is_some());

    mgr.set_enabled("official.hk", false).unwrap();
    let mut unregistered = Vec::new();
    mgr.hotkeys_mut()
        .sync_os_hotkeys(|_| Ok(99), |id| unregistered.push(id));
    assert_eq!(unregistered, vec![77]);
}

#[test]
fn hotkey_overrides_apply_and_fall_back_on_conflict() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(CoreExtension::new())).unwrap();
    mgr.register(Box::new(FullContractExtension {
        manifest: make_manifest("official.over", ExtensionKind::OfficialExtension),
        hotkey: HotkeySpec::parse("Alt+O").unwrap(),
        calls: Arc::new(Mutex::new(Vec::new())),
        deactivate_count: Arc::new(AtomicUsize::new(0)),
    }))
    .unwrap();

    let mut overrides = BTreeMap::new();
    overrides.insert(
        CMD_SEARCH_TOGGLE.into(),
        HotkeySpec::parse("Ctrl+Space").unwrap(),
    );
    // Conflicts with core's overridden Ctrl+Space -> falls back to default Alt+O
    overrides.insert(
        "official.over.hotkey".into(),
        HotkeySpec::parse("ctrl + space").unwrap(),
    );
    mgr.activate_all(&BTreeSet::new(), &overrides);

    let bindings = mgr.hotkeys().list();
    let core_hk = bindings.iter().find(|b| b.id == CMD_SEARCH_TOGGLE).unwrap();
    assert_eq!(core_hk.current.display(), "Ctrl+Space");
    assert_eq!(core_hk.default.display(), "Alt+Space");

    let ext_hk = bindings
        .iter()
        .find(|b| b.id == "official.over.hotkey")
        .unwrap();
    assert_eq!(ext_hk.current.display(), "Alt+O");
    assert_eq!(ext_hk.default.display(), "Alt+O");
}

#[test]
fn hotkey_override_persists_across_extension_disable_and_reenable() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    let default_hotkey = HotkeySpec::parse("Alt+R").unwrap();
    let rebound_hotkey = HotkeySpec::parse("Ctrl+Shift+R").unwrap();

    mgr.register(Box::new(FullContractExtension {
        manifest: make_manifest("official.rebind", ExtensionKind::OfficialExtension),
        hotkey: default_hotkey.clone(),
        calls: Arc::new(Mutex::new(Vec::new())),
        deactivate_count: Arc::new(AtomicUsize::new(0)),
    }))
    .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    mgr.hotkeys_mut()
        .rebind(
            "official.rebind.hotkey",
            rebound_hotkey.clone(),
            |_| Ok(1),
            |_| {},
        )
        .unwrap();
    mgr.set_hotkey_override("official.rebind.hotkey", rebound_hotkey.clone());

    mgr.set_enabled("official.rebind", false).unwrap();
    assert!(mgr.hotkeys().list().is_empty());

    mgr.set_enabled("official.rebind", true).unwrap();
    let bindings = mgr.hotkeys().list();
    let hk = bindings
        .iter()
        .find(|b| b.id == "official.rebind.hotkey")
        .unwrap();
    assert_eq!(hk.current, rebound_hotkey);
    assert_eq!(hk.default, default_hotkey);
}

#[test]
fn describe_contributions_and_all_hotkey_slots_with_disabled_plugin() {
    struct DeclaredHotkeyExt {
        manifest: ExtensionManifest,
        hotkey: HotkeyContribution,
    }
    impl NianlaiExtension for DeclaredHotkeyExt {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }
        fn declared_hotkeys(&self) -> Vec<HotkeyContribution> {
            vec![self.hotkey.clone()]
        }
        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            host.register_command(CommandContribution {
                id: self.hotkey.command_id.clone(),
                title: "打开插件".into(),
                description: "".into(),
                handler: Arc::new(FnCommand(Arc::new(Mutex::new(Vec::new())))),
            })?;
            host.register_hotkey(self.hotkey.clone())?;
            Ok(())
        }
        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(CoreExtension::new())).unwrap();
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_PREVIEW_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::PreviewPanel),
    }))
    .unwrap();

    let mut ext_a_manifest = make_manifest("official.active_hk", ExtensionKind::OfficialExtension);
    ext_a_manifest.display_name = "启用插件".into();
    mgr.register(Box::new(DeclaredHotkeyExt {
        manifest: ext_a_manifest,
        hotkey: HotkeyContribution {
            id: "official.active_hk.toggle".into(),
            command_id: "official.active_hk.open".into(),
            default_hotkey: HotkeySpec::parse("Alt+K").unwrap(),
            description: "启用插件热键".into(),
        },
    }))
    .unwrap();

    let mut ext_b_manifest =
        make_manifest("official.disabled_hk", ExtensionKind::OfficialExtension);
    ext_b_manifest.display_name = "已禁用插件".into();
    mgr.register(Box::new(DeclaredHotkeyExt {
        manifest: ext_b_manifest,
        hotkey: HotkeyContribution {
            id: "official.disabled_hk.toggle".into(),
            command_id: "official.disabled_hk.open".into(),
            default_hotkey: HotkeySpec::parse("Alt+D").unwrap(),
            description: "禁用插件热键".into(),
        },
    }))
    .unwrap();

    let mut disabled = BTreeSet::new();
    disabled.insert("official.disabled_hk".into());
    let mut overrides = BTreeMap::new();
    // Override disabled plugin's hotkey to collide with active plugin's Alt+K!
    overrides.insert(
        "official.disabled_hk.toggle".into(),
        HotkeySpec::parse("alt + k").unwrap(),
    );
    mgr.activate_all(&disabled, &overrides);

    // describe_contributions
    assert!(mgr.describe_contributions("unknown.ext").is_none());
    let prev_summary = mgr.describe_contributions(TEST_PREVIEW_GATE_ID).unwrap();
    assert_eq!(
        prev_summary.capabilities,
        vec![HostCapability::PreviewPanel]
    );
    let active_summary = mgr.describe_contributions("official.active_hk").unwrap();
    assert_eq!(
        active_summary.commands,
        vec![("official.active_hk.open".into(), "打开插件".into())]
    );
    let disabled_summary = mgr.describe_contributions("official.disabled_hk").unwrap();
    assert!(disabled_summary.commands.is_empty());

    // all_hotkey_slots includes disabled plugin with Chinese name, override preserved, conflict flagged.
    let slots = mgr.all_hotkey_slots();
    let active_slot = slots
        .iter()
        .find(|s| s.id == "official.active_hk.toggle")
        .unwrap();
    let disabled_slot = slots
        .iter()
        .find(|s| s.id == "official.disabled_hk.toggle")
        .unwrap();

    assert!(active_slot.extension_enabled);
    assert_eq!(active_slot.extension_name, "启用插件");
    assert_eq!(active_slot.conflict_with.as_deref(), Some("禁用插件热键"));

    assert!(!disabled_slot.extension_enabled);
    assert_eq!(disabled_slot.extension_name, "已禁用插件");
    assert_eq!(disabled_slot.default.display(), "Alt+D");
    assert_eq!(disabled_slot.current.display(), "Alt+K");
    assert_eq!(disabled_slot.conflict_with.as_deref(), Some("启用插件热键"));
}
