//! Extension host, contribution registries, settings, hotkey manager, and event bus.

pub mod core_module;
pub mod events;
pub mod host;
pub mod hotkeys;
pub mod settings;

pub use core_module::{
    CMD_APP_QUIT, CMD_FILE_COPY_PATH, CMD_FILE_DELETE, CMD_FILE_OPEN, CMD_FILE_RENAME,
    CMD_FILE_REVEAL, CMD_SEARCH_FULL, CMD_SEARCH_TOGGLE, CMD_SETTINGS_OPEN, CoreCommandCallback,
    CoreExtension, EXT_CORE_ID, core_context_actions,
};
pub use events::{CoreEvent, EventBus, SubscriptionId};
pub use host::{ExtensionManager, ExtensionStatus};
pub use hotkeys::{HotkeyBinding, HotkeyManager};
pub use settings::{
    AppSettings, DEFAULT_FONT_SIZE, DEFAULT_UI_SCALE_PERCENT, ExclusionRuleSetting,
    MAX_FONT_SIZE, MAX_UI_SCALE_PERCENT, MIN_FONT_SIZE, MIN_UI_SCALE_PERCENT, ThemeId,
};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use nianlai_ext_sdk::{
        ActionGroup, CommandContribution, CommandHandler, ContextActionContribution,
        ContextActionSort, ContextMenuPolicy, EXT_API_VERSION, ExtensionHost, ExtensionKind,
        ExtensionManifest, FileCategory, FileEntry, FilePredicate, HostCapability,
        HostThumbnailProvider, HotkeyContribution, HotkeySpec, NianlaiError, NianlaiExtension,
        Permission, PreviewContent, PreviewProvider, PreviewProviderInfo, Result, SearchProvider,
        SearchQuery, SearchResultItem, SettingField, SettingFieldKind, TrayEntryContribution,
    };
    use nianlai_store::{AppDataPaths, AppStorage, RunMode, SqliteAppStorage, StorageScope};
    use parking_lot::Mutex;
    use tempfile::TempDir;

    use super::*;

    fn open_test_storage() -> (TempDir, Arc<SqliteAppStorage>) {
        let dir = TempDir::new().unwrap();
        let paths = AppDataPaths {
            mode: RunMode::Custom,
            scope: StorageScope::User,
            root: dir.path().to_path_buf(),
        };
        let storage = Arc::new(SqliteAppStorage::open(paths).unwrap());
        (dir, storage)
    }

    fn make_manifest(id: &str, kind: ExtensionKind) -> ExtensionManifest {
        ExtensionManifest {
            id: id.into(),
            display_name: id.into(),
            version: "1.0.0".into(),
            api_version: EXT_API_VERSION,
            kind,
            description: format!("test extension {id}"),
            icon_key: None,
            permissions: vec![Permission::Storage],
            can_disable: kind != ExtensionKind::Core,
            default_enabled: true,
        }
    }

    fn sample_image_entry() -> FileEntry {
        FileEntry {
            id: 1,
            name: "cat.png".into(),
            path: "C:\\pics\\cat.png".into(),
            parent_dir: "C:\\pics".into(),
            extension: "png".into(),
            category: FileCategory::Image,
            size_bytes: 2048,
            modified_ts: 1_700_000_000,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    fn sample_text_entry() -> FileEntry {
        FileEntry {
            id: 2,
            name: "notes.txt".into(),
            path: "C:\\docs\\notes.txt".into(),
            parent_dir: "C:\\docs".into(),
            extension: "txt".into(),
            category: FileCategory::Document,
            size_bytes: 128,
            modified_ts: 1_700_000_000,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    struct FnCommand(Arc<Mutex<Vec<Option<String>>>>);
    impl CommandHandler for FnCommand {
        fn execute(&self, payload: Option<&str>) -> Result<()> {
            self.0.lock().push(payload.map(str::to_string));
            Ok(())
        }
    }

    struct DummySearchProvider {
        id: String,
        priority: i32,
    }
    impl SearchProvider for DummySearchProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn priority(&self) -> i32 {
            self.priority
        }
        fn query(&self, _query: &SearchQuery) -> Vec<SearchResultItem> {
            vec![]
        }
    }

    struct DummyPreviewProvider {
        id: String,
        ext: String,
        content: PreviewContent,
    }
    impl PreviewProvider for DummyPreviewProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn supports(&self, entry: &FileEntry) -> bool {
            entry.extension.eq_ignore_ascii_case(&self.ext)
        }
        fn preview(&self, _entry: &FileEntry) -> Result<PreviewContent> {
            Ok(self.content.clone())
        }
    }

    struct FullContractExtension {
        manifest: ExtensionManifest,
        hotkey: HotkeySpec,
        calls: Arc<Mutex<Vec<Option<String>>>>,
        deactivate_count: Arc<AtomicUsize>,
    }

    impl NianlaiExtension for FullContractExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            let id = &self.manifest.id;
            host.register_command(CommandContribution {
                id: format!("{id}.run"),
                title: "Run".into(),
                description: "Run test command".into(),
                handler: Arc::new(FnCommand(self.calls.clone())),
            })?;
            host.register_hotkey(HotkeyContribution {
                id: format!("{id}.hotkey"),
                command_id: format!("{id}.run"),
                default_hotkey: self.hotkey.clone(),
                description: format!("Hotkey for {id}"),
            })?;
            host.register_search_provider(Arc::new(DummySearchProvider {
                id: format!("{id}.search"),
                priority: 50,
            }))?;
            host.register_context_action(ContextActionContribution {
                id: format!("{id}.action"),
                command_id: format!("{id}.run"),
                label: format!("Action {id}"),
                group: ActionGroup::Advanced,
                source_name: id.clone(),
                predicate: FilePredicate::Categories(vec![FileCategory::Image]),
                order: 10,
            })?;
            host.register_preview_provider(Arc::new(DummyPreviewProvider {
                id: format!("{id}.preview"),
                ext: "png".into(),
                content: PreviewContent::Markdown(format!("preview from {id}")),
            }))?;
            host.register_tray_entry(TrayEntryContribution {
                id: format!("{id}.tray"),
                command_id: format!("{id}.run"),
                label: format!("Tray {id}"),
                hotkey_hint: Some(self.hotkey.display()),
                order: 10,
            })?;
            host.register_settings_schema(vec![SettingField {
                key: "enabled_flag".into(),
                label: "Flag".into(),
                description: "Test toggle".into(),
                kind: SettingFieldKind::Toggle { default: true },
            }])?;
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {
            self.deactivate_count.fetch_add(1, Ordering::SeqCst);
        }
    }

    const TEST_CONTEXT_GATE_ID: &str = "official.ctx-gate";
    const TEST_PREVIEW_GATE_ID: &str = "official.prev-gate";

    struct GateExtension {
        manifest: ExtensionManifest,
        capability: Option<HostCapability>,
    }
    impl NianlaiExtension for GateExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }
        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            if let Some(cap) = self.capability {
                host.claim_capability(cap)?;
            }
            Ok(())
        }
        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    struct FailingActivationExtension {
        manifest: ExtensionManifest,
        should_fail: Arc<AtomicBool>,
    }

    impl NianlaiExtension for FailingActivationExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            let id = &self.manifest.id;
            host.register_command(CommandContribution {
                id: format!("{id}.cmd"),
                title: "Partial".into(),
                description: "".into(),
                handler: Arc::new(FnCommand(Arc::new(Mutex::new(Vec::new())))),
            })?;
            host.register_hotkey(HotkeyContribution {
                id: format!("{id}.hk"),
                command_id: format!("{id}.cmd"),
                default_hotkey: HotkeySpec::parse("Ctrl+Shift+K").unwrap(),
                description: "Partial hotkey".into(),
            })?;
            host.register_search_provider(Arc::new(DummySearchProvider {
                id: format!("{id}.sp"),
                priority: 1,
            }))?;
            host.register_context_action(ContextActionContribution {
                id: format!("{id}.ca"),
                command_id: format!("{id}.cmd"),
                label: "Partial action".into(),
                group: ActionGroup::Advanced,
                source_name: id.clone(),
                predicate: FilePredicate::Any,
                order: 1,
            })?;
            host.register_preview_provider(Arc::new(DummyPreviewProvider {
                id: format!("{id}.pp"),
                ext: "txt".into(),
                content: PreviewContent::MetadataOnly,
            }))?;
            host.register_tray_entry(TrayEntryContribution {
                id: format!("{id}.te"),
                command_id: format!("{id}.cmd"),
                label: "Partial tray".into(),
                hotkey_hint: None,
                order: 1,
            })?;
            host.register_settings_schema(vec![SettingField {
                key: "k".into(),
                label: "K".into(),
                description: "".into(),
                kind: SettingFieldKind::Toggle { default: false },
            }])?;

            if self.should_fail.load(Ordering::SeqCst) {
                return Err(NianlaiError::Other("boom during activate".into()));
            }
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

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

        // Disable clears all 7 contribution registries and releases hotkey
        mgr.set_enabled("official.sample", false).unwrap();
        assert_eq!(deactivate_count.load(Ordering::SeqCst), 1);
        assert!(!mgr.is_enabled("official.sample"));
        assert!(matches!(
            mgr.execute_command("official.sample.run", None),
            Err(NianlaiError::NotFound(_))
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
        mgr.execute_command("official.sample.run", Some("second"))
            .unwrap();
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
            Err(NianlaiError::PermissionDenied(_))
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
            Err(NianlaiError::IncompatibleApiVersion {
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
            Err(NianlaiError::AlreadyRegistered(_))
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
            Err(NianlaiError::NotFound(_))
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
        assert_eq!(*received.lock(), vec![CoreEvent::ThemeChanged(ThemeId::Dark)]);

        assert!(bus.unsubscribe(id));
        assert!(!bus.unsubscribe(id));

        bus.publish(&CoreEvent::SettingsChanged);
        assert_eq!(received.lock().len(), 1);
    }

    #[test]
    fn app_settings_round_trip_and_theme_metadata() {
        let (_dir, storage) = open_test_storage();

        // Missing file loads defaults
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
        custom
            .hotkey_overrides
            .insert("official.capture".into(), HotkeySpec::parse("Alt+A").unwrap());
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
        assert_eq!(routed_loaded.context_menu_policy, routed.context_menu_policy);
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
    fn search_providers_and_tray_entries_are_deterministically_sorted() {
        struct MultiContribExt;
        impl NianlaiExtension for MultiContribExt {
            fn manifest(&self) -> &ExtensionManifest {
                static MANIFEST: std::sync::OnceLock<ExtensionManifest> = std::sync::OnceLock::new();
                MANIFEST.get_or_init(|| {
                    make_manifest("official.multi", ExtensionKind::OfficialFeature)
                })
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
        assert_eq!(tray_ids, vec!["official.tray_first", "official.tray_second"]);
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

    #[derive(Default)]
    struct RecordingClipboard(Arc<Mutex<Vec<String>>>);

    impl nianlai_ext_sdk::HostClipboard for RecordingClipboard {
        fn write_text(&self, text: &str) -> Result<()> {
            self.0.lock().push(text.to_owned());
            Ok(())
        }
    }

    struct ClipboardProbeExtension {
        manifest: ExtensionManifest,
        captured: Arc<Mutex<Option<Arc<dyn nianlai_ext_sdk::HostClipboard>>>>,
        settings_reloads: Arc<AtomicUsize>,
    }

    impl NianlaiExtension for ClipboardProbeExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            let clip = host.clipboard()?;
            *self.captured.lock() = Some(clip);
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}

        fn on_settings_changed(&self, host: &dyn ExtensionHost) {
            if host
                .storage()
                .get_setting_json("k")
                .ok()
                .flatten()
                .is_some()
            {
                self.settings_reloads.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct PrioritizedPreviewProvider {
        id: &'static str,
        priority: i32,
        text: &'static str,
    }

    impl PreviewProvider for PrioritizedPreviewProvider {
        fn id(&self) -> &str {
            self.id
        }

        fn priority(&self) -> i32 {
            self.priority
        }

        fn supports(&self, entry: &FileEntry) -> bool {
            entry.extension.eq_ignore_ascii_case("txt")
        }

        fn preview(&self, _entry: &FileEntry) -> Result<PreviewContent> {
            Ok(PreviewContent::Text {
                text: self.text.to_owned(),
                language: None,
            })
        }
    }

    struct MultiPreviewExtension {
        manifest: ExtensionManifest,
        providers: Vec<Arc<dyn PreviewProvider>>,
    }

    impl NianlaiExtension for MultiPreviewExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            for p in &self.providers {
                host.register_preview_provider(Arc::clone(p))?;
            }
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    struct ActionListExtension {
        manifest: ExtensionManifest,
        actions: Vec<ContextActionContribution>,
    }

    impl NianlaiExtension for ActionListExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            for a in &self.actions {
                host.register_context_action(a.clone())?;
            }
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    #[test]
    fn clipboard_permission_check_and_handle_revocation() {
        let (_dir, storage) = open_test_storage();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut mgr = ExtensionManager::with_clipboard(
            Arc::clone(&storage) as Arc<dyn AppStorage>,
            EventBus::new(),
            Arc::new(RecordingClipboard(Arc::clone(&writes))),
        );

        let mut no_perm = make_manifest("official.noperm", ExtensionKind::OfficialExtension);
        no_perm.permissions = vec![Permission::Storage];
        mgr.register(Box::new(ClipboardProbeExtension {
            manifest: no_perm,
            captured: Arc::new(Mutex::new(None)),
            settings_reloads: Arc::new(AtomicUsize::new(0)),
        }))
        .unwrap();

        let mut with_perm = make_manifest("official.withperm", ExtensionKind::OfficialExtension);
        with_perm.permissions = vec![Permission::ClipboardWrite, Permission::Storage];
        let captured = Arc::new(Mutex::new(None));
        let reloads = Arc::new(AtomicUsize::new(0));
        mgr.register(Box::new(ClipboardProbeExtension {
            manifest: with_perm,
            captured: Arc::clone(&captured),
            settings_reloads: Arc::clone(&reloads),
        }))
        .unwrap();

        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
        assert!(!mgr.list_statuses()[0].active);
        assert!(
            mgr.list_statuses()[0]
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("ClipboardWrite"))
        );

        let old_handle = captured.lock().clone().expect("clipboard handle captured");
        old_handle.write_text("42").unwrap();
        assert_eq!(*writes.lock(), vec!["42"]);

        mgr.set_enabled("official.withperm", false).unwrap();
        assert!(matches!(
            old_handle.write_text("stale"),
            Err(NianlaiError::PermissionDenied(_))
        ));

        // Even after re-enabling, the handle from the previous activation remains revoked.
        mgr.set_enabled("official.withperm", true).unwrap();
        assert!(matches!(
            old_handle.write_text("still-stale"),
            Err(NianlaiError::PermissionDenied(_))
        ));
        let fresh_handle = captured.lock().clone().unwrap();
        fresh_handle.write_text("99").unwrap();
        assert_eq!(*writes.lock(), vec!["42", "99"]);

        // Settings-change hook sees persisted storage value.
        storage
            .for_extension("official.withperm")
            .unwrap()
            .set_setting_json("k", serde_json::json!(true))
            .unwrap();
        mgr.notify_settings_changed("official.withperm");
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn capability_conflict_sort_policy_file_read_permission_and_notifier() {
        use std::fs;
        use std::path::Path;
        use nianlai_ext_sdk::{HostFileReader, HostNotifier};

        struct RecordingThumbs(Arc<Mutex<Vec<(String, u32)>>>);
        impl HostThumbnailProvider for RecordingThumbs {
            fn thumbnail_png(&self, path: &Path, size_px: u32) -> Result<Option<Vec<u8>>> {
                self.0
                    .lock()
                    .push((path.to_string_lossy().into_owned(), size_px));
                Ok(Some(vec![0x89, 0x50, 0x4E, 0x47]))
            }
        }

        struct FsProbeExtension {
            manifest: ExtensionManifest,
            reader: Arc<Mutex<Option<Arc<dyn HostFileReader>>>>,
            thumbs: Arc<Mutex<Option<Arc<dyn HostThumbnailProvider>>>>,
            notifier: Arc<Mutex<Option<Arc<dyn HostNotifier>>>>,
        }
        impl NianlaiExtension for FsProbeExtension {
            fn manifest(&self) -> &ExtensionManifest {
                &self.manifest
            }
            fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
                *self.notifier.lock() = Some(host.notifier());
                *self.reader.lock() = Some(host.file_reader()?);
                *self.thumbs.lock() = Some(host.thumbnail_provider()?);
                Ok(())
            }
            fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
        }

        let (dir, storage) = open_test_storage();
        let sample = dir.path().join("hello.txt");
        fs::write(&sample, b"abcdef").unwrap();

        let events = EventBus::new();
        let messages = Arc::new(Mutex::new(Vec::new()));
        let messages_c = Arc::clone(&messages);
        events.subscribe(move |ev| {
            if let CoreEvent::StatusMessage(msg) = ev {
                messages_c.lock().push(msg.clone());
            }
        });
        let thumb_calls = Arc::new(Mutex::new(Vec::new()));

        let mut mgr = ExtensionManager::with_full_services(
            Arc::clone(&storage) as Arc<dyn AppStorage>,
            events.clone(),
            Arc::new(RecordingClipboard::default()),
            Arc::new(RecordingNotifier(events)),
            Arc::new(RecordingThumbs(Arc::clone(&thumb_calls))),
        );
        mgr.register(Box::new(GateExtension {
            manifest: make_manifest(TEST_CONTEXT_GATE_ID, ExtensionKind::OfficialExtension),
            capability: Some(HostCapability::AdvancedContextMenu),
        }))
        .unwrap();
        // Second extension trying to claim the same capability must fail with Conflict.
        mgr.register(Box::new(GateExtension {
            manifest: make_manifest("official.dup-gate", ExtensionKind::OfficialExtension),
            capability: Some(HostCapability::AdvancedContextMenu),
        }))
        .unwrap();
        mgr.register(Box::new(GateExtension {
            manifest: make_manifest(TEST_PREVIEW_GATE_ID, ExtensionKind::OfficialExtension),
            capability: Some(HostCapability::PreviewPanel),
        }))
        .unwrap();

        let mut fs_denied = make_manifest("official.fs-denied", ExtensionKind::OfficialExtension);
        fs_denied.permissions = vec![Permission::Storage];
        mgr.register(Box::new(FsProbeExtension {
            manifest: fs_denied,
            reader: Arc::new(Mutex::new(None)),
            thumbs: Arc::new(Mutex::new(None)),
            notifier: Arc::new(Mutex::new(None)),
        }))
        .unwrap();

        let mut fs_ok = make_manifest("official.fs-ok", ExtensionKind::OfficialExtension);
        fs_ok.permissions = vec![Permission::FileRead, Permission::Storage];
        let reader_slot = Arc::new(Mutex::new(None));
        let thumb_slot = Arc::new(Mutex::new(None));
        let notifier_slot = Arc::new(Mutex::new(None));
        mgr.register(Box::new(FsProbeExtension {
            manifest: fs_ok,
            reader: Arc::clone(&reader_slot),
            thumbs: Arc::clone(&thumb_slot),
            notifier: Arc::clone(&notifier_slot),
        }))
        .unwrap();

        mgr.register(Box::new(MultiPreviewExtension {
            manifest: make_manifest("official.prev_a", ExtensionKind::OfficialExtension),
            providers: vec![
                Arc::new(PrioritizedPreviewProvider {
                    id: "official.prev_a.low",
                    priority: 0,
                    text: "base",
                }),
                Arc::new(PrioritizedPreviewProvider {
                    id: "official.prev_a.high",
                    priority: 10,
                    text: "override",
                }),
            ],
        }))
        .unwrap();
        mgr.register(Box::new(ActionListExtension {
            manifest: make_manifest("official.acts", ExtensionKind::OfficialExtension),
            actions: vec![
                ContextActionContribution {
                    id: "official.acts.first".into(),
                    command_id: "official.acts.first".into(),
                    label: "B动作".into(),
                    group: ActionGroup::Advanced,
                    source_name: "B来源".into(),
                    predicate: FilePredicate::Any,
                    order: 10,
                },
                ContextActionContribution {
                    id: "official.acts.second".into(),
                    command_id: "official.acts.second".into(),
                    label: "A动作".into(),
                    group: ActionGroup::Advanced,
                    source_name: "A来源".into(),
                    predicate: FilePredicate::Any,
                    order: 20,
                },
            ],
        }))
        .unwrap();

        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
        let statuses = mgr.list_statuses();
        let dup_status = statuses
            .iter()
            .find(|s| s.manifest.id == "official.dup-gate")
            .unwrap();
        assert!(!dup_status.active);
        assert!(dup_status.last_error.as_deref().unwrap().contains("already claimed"));

        let denied_status = statuses
            .iter()
            .find(|s| s.manifest.id == "official.fs-denied")
            .unwrap();
        assert!(!denied_status.active);
        assert!(denied_status.last_error.as_deref().unwrap().contains("FileRead"));

        // File reader & thumbnail provider work while active and revoke permanently on deactivation.
        let old_reader = reader_slot.lock().clone().unwrap();
        assert_eq!(old_reader.file_size(&sample).unwrap(), 6);
        let prefix = old_reader.read_prefix(&sample, 4).unwrap();
        assert_eq!(prefix.bytes, b"abcd");
        assert!(prefix.truncated);
        assert!(old_reader.file_size(dir.path()).is_err());

        let c0 = old_reader.read_chunk(&sample, 0, 4).unwrap();
        assert_eq!(c0.bytes, b"abcd");
        assert_eq!(c0.offset, 0);
        assert_eq!(c0.total_size, 6);
        assert!(!c0.eof);

        let c1 = old_reader.read_chunk(&sample, 4, 4).unwrap();
        assert_eq!(c1.bytes, b"ef");
        assert_eq!(c1.offset, 4);
        assert_eq!(c1.total_size, 6);
        assert!(c1.eof);

        let c_empty = old_reader.read_chunk(&sample, 0, 0).unwrap();
        assert!(c_empty.bytes.is_empty());
        assert!(!c_empty.eof);

        let c_past = old_reader.read_chunk(&sample, 6, 4).unwrap();
        assert!(c_past.bytes.is_empty());
        assert_eq!(c_past.offset, 6);
        assert_eq!(c_past.total_size, 6);
        assert!(c_past.eof);

        let c_over = old_reader.read_chunk(&sample, 99, 4).unwrap();
        assert!(c_over.bytes.is_empty());
        assert!(c_over.eof);
        assert!(old_reader.read_chunk(dir.path(), 0, 4).is_err());

        let old_thumb = thumb_slot.lock().clone().unwrap();
        assert_eq!(
            old_thumb.thumbnail_png(&sample, 64).unwrap(),
            Some(vec![0x89, 0x50, 0x4E, 0x47])
        );
        assert_eq!(thumb_calls.lock().len(), 1);
        assert_eq!(thumb_calls.lock()[0].1, 64);

        let old_notifier = notifier_slot.lock().clone().unwrap();
        old_notifier.notify("hi");
        assert_eq!(*messages.lock(), vec!["hi"]);

        mgr.set_enabled("official.fs-ok", false).unwrap();
        assert!(matches!(
            old_reader.read_prefix(&sample, 4),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            old_reader.read_chunk(&sample, 0, 4),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            old_thumb.thumbnail_png(&sample, 64),
            Err(NianlaiError::PermissionDenied(_))
        ));
        old_notifier.notify("muted");
        assert_eq!(*messages.lock(), vec!["hi"]);

        mgr.set_enabled("official.fs-ok", true).unwrap();
        assert!(matches!(
            old_reader.file_size(&sample),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            old_thumb.thumbnail_png(&sample, 64),
            Err(NianlaiError::PermissionDenied(_))
        ));
        let fresh_thumb = thumb_slot.lock().clone().unwrap();
        assert!(fresh_thumb.thumbnail_png(&sample, 96).unwrap().is_some());
        assert_eq!(thumb_calls.lock().len(), 2);

        // Preview priority & host-owned context-menu policy
        let txt = sample_text_entry();
        assert_eq!(
            mgr.preview_for(&txt).unwrap(),
            Some(PreviewContent::Text {
                text: "override".into(),
                language: None,
            })
        );
        let default_ids: Vec<_> = mgr
            .context_actions_for(&txt)
            .1
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(default_ids, vec!["official.acts.first", "official.acts.second"]);

        mgr.set_context_menu_policy(ContextMenuPolicy {
            pinned_action_ids: Vec::new(),
            sort_mode: ContextActionSort::Source,
        });
        let source_ids: Vec<_> = mgr
            .context_actions_for(&txt)
            .1
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(source_ids, vec!["official.acts.second", "official.acts.first"]);

        mgr.set_context_menu_policy(ContextMenuPolicy {
            pinned_action_ids: Vec::new(),
            sort_mode: ContextActionSort::Label,
        });
        let label_ids: Vec<_> = mgr
            .context_actions_for(&txt)
            .1
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(label_ids, vec!["official.acts.second", "official.acts.first"]);

        // Disabling capability holder hides Advanced actions cleanly.
        mgr.set_enabled(TEST_CONTEXT_GATE_ID, false).unwrap();
        assert!(!mgr.has_capability(HostCapability::AdvancedContextMenu));
        assert!(mgr.context_actions_for(&txt).1.is_empty());
    }

    struct RecordingNotifier(EventBus);
    impl nianlai_ext_sdk::HostNotifier for RecordingNotifier {
        fn notify(&self, message: &str) {
            self.0.publish(&CoreEvent::StatusMessage(message.to_owned()));
        }
    }

    #[test]
    fn resolved_context_actions_pinning_grouping_and_all_advanced_listing() {
        let (_dir, storage) = open_test_storage();
        let mut mgr = ExtensionManager::new(storage, EventBus::new());
        mgr.register(Box::new(CoreExtension::new())).unwrap();
        mgr.register(Box::new(GateExtension {
            manifest: make_manifest(TEST_CONTEXT_GATE_ID, ExtensionKind::OfficialExtension),
            capability: Some(HostCapability::AdvancedContextMenu),
        }))
        .unwrap();

        let mut zeta = make_manifest("official.zeta", ExtensionKind::OfficialExtension);
        zeta.display_name = "乙插件".into();
        mgr.register(Box::new(ActionListExtension {
            manifest: zeta,
            actions: vec![
                ContextActionContribution {
                    id: "official.zeta.b".into(),
                    command_id: "official.zeta.b".into(),
                    label: "乙-B".into(),
                    group: ActionGroup::Advanced,
                    source_name: "乙".into(),
                    predicate: FilePredicate::Any,
                    order: 20,
                },
                ContextActionContribution {
                    id: "official.zeta.img".into(),
                    command_id: "official.zeta.img".into(),
                    label: "乙-图片专用".into(),
                    group: ActionGroup::Advanced,
                    source_name: "乙".into(),
                    predicate: FilePredicate::Categories(vec![FileCategory::Image]),
                    order: 10,
                },
            ],
        }))
        .unwrap();

        let mut alpha = make_manifest("official.alpha", ExtensionKind::OfficialExtension);
        alpha.display_name = "甲插件".into();
        mgr.register(Box::new(ActionListExtension {
            manifest: alpha,
            actions: vec![
                ContextActionContribution {
                    id: "official.alpha.two".into(),
                    command_id: "official.alpha.two".into(),
                    label: "A项".into(),
                    group: ActionGroup::Advanced,
                    source_name: "甲".into(),
                    predicate: FilePredicate::Any,
                    order: 20,
                },
                ContextActionContribution {
                    id: "official.alpha.one".into(),
                    command_id: "official.alpha.one".into(),
                    label: "Z项".into(),
                    group: ActionGroup::Advanced,
                    source_name: "甲".into(),
                    predicate: FilePredicate::Any,
                    order: 10,
                },
            ],
        }))
        .unwrap();

        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
        mgr.set_context_menu_policy(ContextMenuPolicy {
            pinned_action_ids: vec!["official.zeta.b".into()],
            sort_mode: ContextActionSort::Order,
        });

        let txt = sample_text_entry();
        let (core, pinned, grouped) = mgr.resolved_context_actions_for(&txt);
        assert_eq!(core.len(), 5);
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].action.id, "official.zeta.b");
        assert!(pinned[0].pinned);
        assert_eq!(pinned[0].extension_name, "乙插件");
        let grouped_ids: Vec<_> = grouped.iter().map(|a| a.action.id.as_str()).collect();
        assert_eq!(grouped_ids, vec!["official.alpha.one", "official.alpha.two"]);

        // Switch intra-plugin sort to Label.
        mgr.set_context_menu_policy(ContextMenuPolicy {
            pinned_action_ids: vec!["official.zeta.b".into()],
            sort_mode: ContextActionSort::Label,
        });
        let (_, _, grouped_label) = mgr.resolved_context_actions_for(&txt);
        let grouped_label_ids: Vec<_> = grouped_label
            .iter()
            .map(|a| a.action.id.as_str())
            .collect();
        assert_eq!(
            grouped_label_ids,
            vec!["official.alpha.two", "official.alpha.one"]
        );

        // all_registered_advanced_actions includes predicate-filtered actions regardless of gate state.
        mgr.set_enabled(TEST_CONTEXT_GATE_ID, false).unwrap();
        let (core2, pinned2, grouped2) = mgr.resolved_context_actions_for(&txt);
        assert_eq!(core2.len(), 5);
        assert!(pinned2.is_empty());
        assert!(grouped2.is_empty());

        let all_adv = mgr.all_registered_advanced_actions();
        assert_eq!(all_adv.len(), 4);
        assert!(all_adv.iter().any(|a| a.action.id == "official.zeta.img"));
        assert!(
            all_adv
                .iter()
                .find(|a| a.action.id == "official.zeta.b")
                .unwrap()
                .pinned
        );
    }

    #[test]
    fn preview_winner_selection_routes_specificity_priority_id_and_custom_pool() {
        struct SpecPreviewProvider {
            id: &'static str,
            priority: i32,
            spec: u8,
            exts: &'static [&'static str],
        }
        impl PreviewProvider for SpecPreviewProvider {
            fn id(&self) -> &str {
                self.id
            }
            fn priority(&self) -> i32 {
                self.priority
            }
            fn supports(&self, _entry: &FileEntry) -> bool {
                true
            }
            fn supports_specificity(&self, _entry: &FileEntry) -> Option<u8> {
                Some(self.spec)
            }
            fn supported_extensions(&self) -> Vec<String> {
                self.exts.iter().map(|s| (*s).to_owned()).collect()
            }
            fn preview(&self, _entry: &FileEntry) -> Result<PreviewContent> {
                Ok(PreviewContent::MetadataOnly)
            }
        }

        let (_dir, storage) = open_test_storage();
        let mut mgr = ExtensionManager::new(storage, EventBus::new());
        mgr.register(Box::new(GateExtension {
            manifest: make_manifest(TEST_PREVIEW_GATE_ID, ExtensionKind::OfficialExtension),
            capability: Some(HostCapability::PreviewPanel),
        }))
        .unwrap();
        let mut prev_manifest = make_manifest("official.prevpool", ExtensionKind::OfficialExtension);
        prev_manifest.display_name = "预览池".into();
        mgr.register(Box::new(MultiPreviewExtension {
            manifest: prev_manifest,
            providers: vec![
                Arc::new(SpecPreviewProvider {
                    id: "official.prev.generic_high",
                    priority: 500,
                    spec: 0,
                    exts: &[],
                }),
                Arc::new(SpecPreviewProvider {
                    id: "official.prev.cat_low",
                    priority: 10,
                    spec: 10,
                    exts: &[],
                }),
                Arc::new(SpecPreviewProvider {
                    id: "official.prev.exact_b",
                    priority: 5,
                    spec: 20,
                    exts: &["png"],
                }),
                Arc::new(SpecPreviewProvider {
                    id: "official.prev.exact_a",
                    priority: 5,
                    spec: 20,
                    exts: &["png"],
                }),
            ],
        }))
        .unwrap();
        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

        let img = sample_image_entry();
        assert_eq!(mgr.preview_provider_infos().len(), 4);
        assert_eq!(mgr.preview_candidates_for(&img).len(), 4);

        // Tie on specificity(20) and priority(5) -> smallest id wins.
        assert_eq!(
            mgr.resolve_preview_winner(&img, &[]),
            Some("official.prev.exact_a".into())
        );

        // Custom candidate with exact extension and higher priority beats static.
        let custom_high = PreviewProviderInfo {
            id: "official.custom.png_view".into(),
            extension_id: "official.custom".into(),
            extension_name: "自定义预览".into(),
            priority: 100,
            supported_extensions: vec!["PNG".into()],
        };
        assert_eq!(
            mgr.resolve_preview_winner(&img, std::slice::from_ref(&custom_high)),
            Some("official.custom.png_view".into())
        );

        // User route override beats specificity and priority across static + custom pool.
        mgr.set_preview_route(".PNG", Some("official.prev.generic_high".into()));
        assert_eq!(
            mgr.resolve_preview_winner(&img, std::slice::from_ref(&custom_high)),
            Some("official.prev.generic_high".into())
        );
        assert_eq!(
            mgr.preview_provider_for(&img).map(|p| p.id().to_owned()),
            Some("official.prev.generic_high".into())
        );

        // Clearing route restores normal ranking.
        mgr.set_preview_route("png", None);
        assert_eq!(
            mgr.resolve_preview_winner(&img, std::slice::from_ref(&custom_high)),
            Some("official.custom.png_view".into())
        );

        // Disabling PreviewPanel gate yields None.
        mgr.set_enabled(TEST_PREVIEW_GATE_ID, false).unwrap();
        assert_eq!(mgr.resolve_preview_winner(&img, &[custom_high]), None);
        assert!(mgr.preview_candidates_for(&img).is_empty());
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
        assert_eq!(prev_summary.capabilities, vec![HostCapability::PreviewPanel]);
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

    #[test]
    fn clipboard_least_privilege_generation_revocation_and_subscription_lifecycle() {
        use nianlai_ext_sdk::{
            BlobRef, ClipboardPayload, ClipboardReadResult, ClipboardSubscription, ExtBlobBucket,
            ExtensionStorage, HostClipboard, HostClipboardMonitor, StorageBucket,
        };

        struct FakeClipboard {
            writes: Arc<Mutex<Vec<ClipboardPayload>>>,
            pastes: Arc<Mutex<Vec<Option<isize>>>>,
        }
        impl HostClipboard for FakeClipboard {
            fn write_text(&self, text: &str) -> Result<()> {
                self.writes
                    .lock()
                    .push(ClipboardPayload::Text(text.to_owned()));
                Ok(())
            }
            fn write_payload(&self, payload: &ClipboardPayload) -> Result<u32> {
                self.writes.lock().push(payload.clone());
                Ok(77)
            }
            fn read_current(&self) -> Result<ClipboardReadResult> {
                Ok(ClipboardReadResult::Content {
                    payload: ClipboardPayload::Text("secret".into()),
                    sequence: 9,
                })
            }
            fn sequence_number(&self) -> u32 {
                9
            }
            fn capture_foreground_window(&self) -> Option<isize> {
                Some(0x1234)
            }
            fn paste_to_target(&self, target_hwnd: Option<isize>) -> Result<bool> {
                self.pastes.lock().push(target_hwnd);
                Ok(true)
            }
        }

        type ChangeCallback = Arc<dyn Fn(u32) + Send + Sync>;

        struct FakeMonitor {
            callbacks: Arc<Mutex<Vec<ChangeCallback>>>,
            cancels: Arc<AtomicUsize>,
        }
        impl HostClipboardMonitor for FakeMonitor {
            fn subscribe(&self, on_change: ChangeCallback) -> Result<ClipboardSubscription> {
                self.callbacks.lock().push(on_change);
                let cancels = Arc::clone(&self.cancels);
                Ok(ClipboardSubscription::new(move || {
                    cancels.fetch_add(1, Ordering::SeqCst);
                }))
            }
        }

        struct ClipExt {
            manifest: ExtensionManifest,
            writer_slot: Arc<Mutex<Option<Arc<dyn HostClipboard>>>>,
            reader_slot: Arc<Mutex<Option<Arc<dyn HostClipboard>>>>,
            storage_slot: Arc<Mutex<Option<Arc<dyn ExtensionStorage>>>>,
            sub_slot: Arc<Mutex<Option<ClipboardSubscription>>>,
            events: Arc<Mutex<Vec<u32>>>,
            fail_activate: Arc<AtomicBool>,
            hotkey: Option<HotkeyContribution>,
        }
        impl NianlaiExtension for ClipExt {
            fn manifest(&self) -> &ExtensionManifest {
                &self.manifest
            }
            fn declared_hotkeys(&self) -> Vec<HotkeyContribution> {
                self.hotkey.iter().cloned().collect()
            }
            fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
                if let Ok(w) = host.clipboard() {
                    *self.writer_slot.lock() = Some(w);
                }
                if let Ok(r) = host.clipboard_reader() {
                    *self.reader_slot.lock() = Some(r);
                }
                if let Ok(s) = host.storage_handle() {
                    *self.storage_slot.lock() = Some(s);
                }
                if let Some(hk) = &self.hotkey {
                    host.register_command(CommandContribution {
                        id: hk.command_id.clone(),
                        title: "Clip".into(),
                        description: "".into(),
                        handler: Arc::new(FnCommand(Arc::new(Mutex::new(Vec::new())))),
                    })?;
                    host.register_hotkey(hk.clone())?;
                }
                if self.manifest.permissions.contains(&Permission::ClipboardRead) {
                    let events = Arc::clone(&self.events);
                    let sub = host.subscribe_clipboard(Arc::new(move |seq| {
                        events.lock().push(seq);
                    }))?;
                    *self.sub_slot.lock() = Some(sub);
                }
                if self.fail_activate.load(Ordering::SeqCst) {
                    return Err(NianlaiError::Other("partial clip failure".into()));
                }
                Ok(())
            }
            fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
        }

        let (_dir, storage) = open_test_storage();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let pastes = Arc::new(Mutex::new(Vec::new()));
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(AtomicUsize::new(0));
        let mut mgr = ExtensionManager::new(storage, EventBus::new());
        mgr.set_clipboard_backend(Arc::new(FakeClipboard {
            writes: Arc::clone(&writes),
            pastes: Arc::clone(&pastes),
        }));
        mgr.set_clipboard_monitor(Arc::new(FakeMonitor {
            callbacks: Arc::clone(&callbacks),
            cancels: Arc::clone(&cancels),
        }));

        // Writer-only extension
        let mut w_manifest = make_manifest("official.clip-writer", ExtensionKind::OfficialExtension);
        w_manifest.permissions = vec![Permission::ClipboardWrite];
        let w_slot = Arc::new(Mutex::new(None));
        let w_reader_slot = Arc::new(Mutex::new(None));
        let w_storage_slot = Arc::new(Mutex::new(None));
        mgr.register(Box::new(ClipExt {
            manifest: w_manifest,
            writer_slot: Arc::clone(&w_slot),
            reader_slot: Arc::clone(&w_reader_slot),
            storage_slot: Arc::clone(&w_storage_slot),
            sub_slot: Arc::new(Mutex::new(None)),
            events: Arc::new(Mutex::new(Vec::new())),
            fail_activate: Arc::new(AtomicBool::new(false)),
            hotkey: None,
        }))
        .unwrap();

        // Reader + Storage extension with hotkey
        let mut r_manifest = make_manifest("official.clip-reader", ExtensionKind::OfficialExtension);
        r_manifest.permissions = vec![Permission::ClipboardRead, Permission::Storage];
        let r_writer_slot = Arc::new(Mutex::new(None));
        let r_slot = Arc::new(Mutex::new(None));
        let r_storage_slot = Arc::new(Mutex::new(None));
        let r_sub_slot = Arc::new(Mutex::new(None));
        let r_events = Arc::new(Mutex::new(Vec::new()));
        mgr.register(Box::new(ClipExt {
            manifest: r_manifest,
            writer_slot: Arc::clone(&r_writer_slot),
            reader_slot: Arc::clone(&r_slot),
            storage_slot: Arc::clone(&r_storage_slot),
            sub_slot: Arc::clone(&r_sub_slot),
            events: Arc::clone(&r_events),
            fail_activate: Arc::new(AtomicBool::new(false)),
            hotkey: Some(HotkeyContribution {
                id: "official.clip-reader.toggle".into(),
                command_id: "official.clip-reader.open".into(),
                default_hotkey: HotkeySpec::parse("Alt+V").unwrap(),
                description: "打开剪贴板测试".into(),
            }),
        }))
        .unwrap();

        // Flaky extension that fails activate after subscribing
        let mut f_manifest = make_manifest("official.clip-flaky", ExtensionKind::OfficialExtension);
        f_manifest.permissions = vec![Permission::ClipboardRead];
        let f_events = Arc::new(Mutex::new(Vec::new()));
        let f_sub_slot = Arc::new(Mutex::new(None));
        mgr.register(Box::new(ClipExt {
            manifest: f_manifest,
            writer_slot: Arc::new(Mutex::new(None)),
            reader_slot: Arc::new(Mutex::new(None)),
            storage_slot: Arc::new(Mutex::new(None)),
            sub_slot: Arc::clone(&f_sub_slot),
            events: Arc::clone(&f_events),
            fail_activate: Arc::new(AtomicBool::new(true)),
            hotkey: None,
        }))
        .unwrap();

        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

        // Flaky activate rolled back and cancelled its subscription immediately even though guard is held.
        assert_eq!(cancels.load(Ordering::SeqCst), 1);
        assert!(f_sub_slot.lock().is_some());
        (callbacks.lock()[1])(100);
        assert!(f_events.lock().is_empty());

        // Least-privilege separation: writer-only cannot read or use storage_handle
        let writer = w_slot.lock().clone().unwrap();
        assert!(w_reader_slot.lock().is_none());
        assert!(w_storage_slot.lock().is_none());
        assert!(mgr.clipboard_reader_for("official.clip-writer").is_none());
        writer.write_text("hi").unwrap();
        assert_eq!(
            writer
                .write_payload(&ClipboardPayload::Text("payload".into()))
                .unwrap(),
            77
        );
        assert_eq!(writer.capture_foreground_window(), Some(0x1234));
        assert!(writer.paste_to_target(Some(0x1234)).unwrap());
        assert!(matches!(
            writer.read_current(),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert_eq!(writer.sequence_number(), 0);
        assert_eq!(writes.lock().len(), 2);
        assert_eq!(*pastes.lock(), vec![Some(0x1234)]);

        // Least-privilege separation: reader-only cannot write or capture/paste
        let reader = r_slot.lock().clone().unwrap();
        assert!(r_writer_slot.lock().is_none());
        assert!(mgr.clipboard_for("official.clip-reader").is_none());
        assert!(mgr.clipboard_reader_for("official.clip-reader").is_some());
        assert_eq!(reader.sequence_number(), 9);
        assert_eq!(
            reader.read_current().unwrap(),
            ClipboardReadResult::Content {
                payload: ClipboardPayload::Text("secret".into()),
                sequence: 9,
            }
        );
        assert!(matches!(
            reader.write_text("nope"),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            reader.write_payload(&ClipboardPayload::Text("nope".into())),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert_eq!(reader.capture_foreground_window(), None);
        assert!(matches!(
            reader.paste_to_target(Some(1)),
            Err(NianlaiError::PermissionDenied(_))
        ));

        // Active storage handle works
        let store_handle = r_storage_slot.lock().clone().unwrap();
        store_handle
            .set_setting_json("k", serde_json::json!(123))
            .unwrap();
        assert_eq!(
            store_handle.get_setting_json("k").unwrap(),
            Some(serde_json::json!(123))
        );
        let blob = store_handle
            .put_blob(ExtBlobBucket::Data, "item.bin", b"abc")
            .unwrap();
        assert_eq!(store_handle.get_blob(&blob).unwrap(), Some(b"abc".to_vec()));

        // Active subscription delivers events
        let reader_cb = Arc::clone(&callbacks.lock()[0]);
        reader_cb(1);
        assert_eq!(*r_events.lock(), vec![1]);
        assert_eq!(mgr.hotkeys().list().len(), 1);

        // Deactivate revokes writer, reader, storage_handle, hotkey, and cancels subscription
        // even while old returned ClipboardSubscription guard is still retained.
        mgr.set_enabled("official.clip-writer", false).unwrap();
        assert!(matches!(
            writer.write_text("after"),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            writer.write_payload(&ClipboardPayload::Text("after".into())),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert_eq!(writer.capture_foreground_window(), None);
        assert!(matches!(
            writer.paste_to_target(None),
            Err(NianlaiError::PermissionDenied(_))
        ));

        mgr.set_enabled("official.clip-reader", false).unwrap();
        assert_eq!(cancels.load(Ordering::SeqCst), 2);
        assert!(mgr.hotkeys().list().is_empty());
        assert!(matches!(
            reader.read_current(),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert_eq!(reader.sequence_number(), 0);
        let dummy_blob = BlobRef {
            bucket: StorageBucket::Data,
            namespace: "official.clip-reader".into(),
            key: "item.bin".into(),
        };
        assert!(matches!(
            store_handle.get_setting_json("k"),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            store_handle.set_setting_json("k", serde_json::json!(1)),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            store_handle.remove_setting("k"),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            store_handle.put_blob(ExtBlobBucket::Data, "x.bin", b"x"),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            store_handle.get_blob(&dummy_blob),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            store_handle.delete_blob(&dummy_blob),
            Err(NianlaiError::PermissionDenied(_))
        ));
        reader_cb(2);
        assert_eq!(*r_events.lock(), vec![1]);

        // Re-enable mints a fresh generation: old handles remain revoked, new subscription & hotkey work without duplicates.
        mgr.set_enabled("official.clip-reader", true).unwrap();
        assert_eq!(mgr.hotkeys().list().len(), 1);
        assert_eq!(
            mgr.all_hotkey_slots()
                .iter()
                .filter(|s| s.id == "official.clip-reader.toggle")
                .count(),
            1
        );
        assert!(matches!(
            reader.read_current(),
            Err(NianlaiError::PermissionDenied(_))
        ));
        assert!(matches!(
            store_handle.get_setting_json("k"),
            Err(NianlaiError::PermissionDenied(_))
        ));
        reader_cb(3);
        let fresh_cb = Arc::clone(&callbacks.lock()[2]);
        fresh_cb(4);
        assert_eq!(*r_events.lock(), vec![1, 4]);

        // Dropping the caller's returned ClipboardSubscription immediately cancels the underlying OS subscription.
        let held_sub = r_sub_slot.lock().take().unwrap();
        drop(held_sub);
        assert_eq!(cancels.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn official_tray_entries_and_plugin_icon_png_contract() {
        struct TrayIconExtension {
            manifest: ExtensionManifest,
            tray_entry: Option<TrayEntryContribution>,
            icon_png: Option<&'static [u8]>,
        }

        impl NianlaiExtension for TrayIconExtension {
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
}
