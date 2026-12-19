//! Extension host, contribution registries, settings, hotkey manager, and event bus.

pub mod core_module;
pub mod events;
pub mod host;
pub mod hotkeys;
pub mod settings;

pub use core_module::{
    CMD_APP_QUIT, CMD_FILE_COPY_PATH, CMD_FILE_DELETE, CMD_FILE_OPEN, CMD_FILE_RENAME,
    CMD_FILE_REVEAL, CMD_SEARCH_FULL, CMD_SEARCH_TOGGLE, CMD_SETTINGS_OPEN, CoreCommandCallback,
    CoreExtension, EXT_CONTEXT_MENU_ID, EXT_CORE_ID, EXT_PREVIEW_ID, core_context_actions,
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
        EXT_API_VERSION, ExtensionHost, ExtensionKind, ExtensionManifest, FileCategory, FileEntry,
        FilePredicate, HotkeyContribution, HotkeySpec, NianlaiError, NianlaiExtension, Permission,
        PreviewContent, PreviewProvider, Result, SearchProvider, SearchQuery, SearchResultItem,
        SettingField, SettingFieldKind, TrayEntryContribution,
    };
    use nianlai_store::{AppDataPaths, RunMode, SqliteAppStorage, StorageScope};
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

    struct GateExtension(ExtensionManifest);
    impl NianlaiExtension for GateExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.0
        }
        fn activate(&self, _host: &mut dyn ExtensionHost) -> Result<()> {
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
        mgr.register(Box::new(GateExtension(make_manifest(
            EXT_CONTEXT_MENU_ID,
            ExtensionKind::OfficialExtension,
        ))))
        .unwrap();
        mgr.register(Box::new(GateExtension(make_manifest(
            EXT_PREVIEW_ID,
            ExtensionKind::OfficialExtension,
        ))))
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
            mgr.register(Box::new(GateExtension(bad))),
            Err(NianlaiError::IncompatibleApiVersion {
                expected: EXT_API_VERSION,
                actual,
            }) if actual == EXT_API_VERSION + 9
        ));

        let good = make_manifest("official.dup", ExtensionKind::OfficialFeature);
        mgr.register(Box::new(GateExtension(good.clone()))).unwrap();
        assert!(matches!(
            mgr.register(Box::new(GateExtension(good))),
            Err(NianlaiError::AlreadyRegistered(_))
        ));
    }

    #[test]
    fn partial_activate_failure_rolls_back_all_contributions() {
        let (_dir, storage) = open_test_storage();
        let mut mgr = ExtensionManager::new(storage, EventBus::new());
        mgr.register(Box::new(GateExtension(make_manifest(
            EXT_CONTEXT_MENU_ID,
            ExtensionKind::OfficialExtension,
        ))))
        .unwrap();
        mgr.register(Box::new(GateExtension(make_manifest(
            EXT_PREVIEW_ID,
            ExtensionKind::OfficialExtension,
        ))))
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
        mgr.register(Box::new(GateExtension(make_manifest(
            EXT_CONTEXT_MENU_ID,
            ExtensionKind::OfficialExtension,
        ))))
        .unwrap();
        mgr.register(Box::new(GateExtension(make_manifest(
            EXT_PREVIEW_ID,
            ExtensionKind::OfficialExtension,
        ))))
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
        mgr.set_enabled(EXT_CONTEXT_MENU_ID, false).unwrap();
        let (core, adv) = mgr.context_actions_for(&img);
        assert_eq!(core.len(), 5);
        assert!(adv.is_empty());
        assert!(mgr.preview_for(&img).unwrap().is_some());

        // Re-enable context-menu, disable preview: Advanced returns, preview becomes None
        mgr.set_enabled(EXT_CONTEXT_MENU_ID, true).unwrap();
        mgr.set_enabled(EXT_PREVIEW_ID, false).unwrap();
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
        assert_eq!(defaults.effective_font_size_px(), 15.0);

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
        assert_eq!(legacy.font_size, 15);
        assert_eq!(legacy.ui_scale_percent, 100);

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
}
