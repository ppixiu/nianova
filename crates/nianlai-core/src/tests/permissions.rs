use super::*;

#[test]
fn file_export_checks_permission_and_activation() {
    use nianlai_ext_sdk::HostFileExporter;

    type ExportSlot = Arc<Mutex<Option<Arc<dyn HostFileExporter>>>>;

    struct ExportProbe {
        manifest: ExtensionManifest,
        slot: ExportSlot,
    }

    impl NianlaiExtension for ExportProbe {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            *self.slot.lock() = Some(host.file_exporter()?);
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    let (dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    let mut register_probe = |id, permitted| {
        let mut manifest = make_manifest(id, ExtensionKind::OfficialExtension);
        if permitted {
            manifest.permissions.push(Permission::FileOps);
        }
        let slot = Arc::new(Mutex::new(None));
        manager
            .register(Box::new(ExportProbe {
                manifest,
                slot: Arc::clone(&slot),
            }))
            .unwrap();
        slot
    };
    let denied = register_probe("export.denied", false);
    let permitted = register_probe("export.permitted", true);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(denied.lock().is_none());
    assert!(!manager.is_active("export.denied"));

    let path = dir.path().join("截图.png");
    let original = permitted.lock().clone().unwrap();
    original.write_export(&path, b"first").unwrap();
    assert!(original.write_export(dir.path(), b"bad target").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    manager.set_enabled("export.permitted", false).unwrap();
    assert!(matches!(
        original.write_export(&path, b"revoked"),
        Err(NianlaiError::PermissionDenied(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    manager.set_enabled("export.permitted", true).unwrap();
    assert!(matches!(
        original.write_export(&path, b"old generation"),
        Err(NianlaiError::PermissionDenied(_))
    ));
    permitted
        .lock()
        .as_ref()
        .unwrap()
        .write_export(&path, b"replacement")
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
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
    use nianlai_ext_sdk::{HostFileReader, HostNotifier};
    use std::fs;
    use std::path::Path;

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
    assert!(
        dup_status
            .last_error
            .as_deref()
            .unwrap()
            .contains("already claimed")
    );

    let denied_status = statuses
        .iter()
        .find(|s| s.manifest.id == "official.fs-denied")
        .unwrap();
    assert!(!denied_status.active);
    assert!(
        denied_status
            .last_error
            .as_deref()
            .unwrap()
            .contains("FileRead")
    );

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
    assert_eq!(
        default_ids,
        vec!["official.acts.first", "official.acts.second"]
    );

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
    assert_eq!(
        source_ids,
        vec!["official.acts.second", "official.acts.first"]
    );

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
    assert_eq!(
        label_ids,
        vec!["official.acts.second", "official.acts.first"]
    );

    // Disabling capability holder hides Advanced actions cleanly.
    mgr.set_enabled(TEST_CONTEXT_GATE_ID, false).unwrap();
    assert!(!mgr.has_capability(HostCapability::AdvancedContextMenu));
    assert!(mgr.context_actions_for(&txt).1.is_empty());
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
            if !self.manifest.permissions.contains(&Permission::Storage) {
                assert!(matches!(
                    host.storage().get_setting_json("test"),
                    Err(NianlaiError::PermissionDenied(_))
                ));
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
            if self
                .manifest
                .permissions
                .contains(&Permission::ClipboardRead)
            {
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
    r_manifest.permissions = vec![
        Permission::ClipboardRead,
        Permission::Storage,
        Permission::GlobalHotkey,
    ];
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

    let ui_handle = mgr.ui_storage_for("official.clip-reader").unwrap();
    assert!(ui_handle.get_setting_json("test").is_ok());
    assert!(matches!(
        mgr.ui_storage_for("official.clip-writer")
            .unwrap()
            .get_setting_json("test"),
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
    assert!(matches!(
        ui_handle.get_setting_json("test"),
        Err(NianlaiError::PermissionDenied(_))
    ));
}

#[test]
fn undeclared_global_hotkey_rolls_back_the_staged_command() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    let id = "official.denied";
    let mut manifest = make_manifest(id, ExtensionKind::OfficialExtension);
    manifest.permissions.clear();
    mgr.register(Box::new(FullContractExtension {
        manifest,
        hotkey: HotkeySpec::parse("Alt+S").unwrap(),
        calls: Default::default(),
        deactivate_count: Default::default(),
    }))
    .unwrap();
    assert!(matches!(
        mgr.set_enabled(id, true),
        Err(NianlaiError::PermissionDenied(_))
    ));
    assert!(!mgr.is_active(id));
    assert!(mgr.hotkeys().list().is_empty());
    assert!(mgr.execute_command("official.denied.run", None).is_err());
}

struct ScreenProbe {
    manifest: ExtensionManifest,
    handle: Arc<Mutex<Option<Arc<dyn nianlai_ext_sdk::HostScreenCapture>>>>,
    fail_activation: bool,
}

impl NianlaiExtension for ScreenProbe {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        *self.handle.lock() = Some(host.screen_capture()?);
        if self.fail_activation {
            return Err(NianlaiError::Platform(
                "capture probe activation failed".into(),
            ));
        }
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

fn screen_probe(
    manager: &mut ExtensionManager,
    id: &str,
    permitted: bool,
    fail_activation: bool,
) -> Arc<Mutex<Option<Arc<dyn nianlai_ext_sdk::HostScreenCapture>>>> {
    let mut manifest = make_manifest(id, ExtensionKind::OfficialExtension);
    if permitted {
        manifest.permissions.push(Permission::ScreenCapture);
    }
    let handle = Arc::new(Mutex::new(None));
    manager
        .register(Box::new(ScreenProbe {
            manifest,
            handle: Arc::clone(&handle),
            fail_activation,
        }))
        .unwrap();
    handle
}

fn screen_capture_sample() -> nianlai_ext_sdk::ScreenSnapshot {
    use nianlai_ext_sdk::{ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot};

    let monitor = ScreenMonitor {
        id: 1,
        bounds: ScreenRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        dpi: 96,
    };
    let frame = ScreenFrame::new(monitor, vec![10, 20, 30, 255]).unwrap();
    ScreenSnapshot::new(vec![frame], ScreenPoint { x: 0, y: 0 }).unwrap()
}

#[test]
fn screen_capture_is_permission_and_generation_scoped() {
    struct CountingCapture(Arc<AtomicUsize>);
    impl nianlai_ext_sdk::HostScreenCapture for CountingCapture {
        fn capture_desktop(&self) -> Result<nianlai_ext_sdk::ScreenSnapshot> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(screen_capture_sample())
        }
    }

    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    let count = Arc::new(AtomicUsize::new(0));
    manager.set_screen_capture_backend(Arc::new(CountingCapture(Arc::clone(&count))));
    let denied = screen_probe(&mut manager, "capture.denied", false, false);
    let permitted = screen_probe(&mut manager, "capture.permitted", true, false);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(denied.lock().is_none());
    assert!(manager.list_statuses().iter().any(|status| {
        status
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("ScreenCapture"))
    }));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let old = permitted.lock().clone().unwrap();
    assert_eq!(
        old.capture_desktop().unwrap().frames()[0].rgba(),
        [10, 20, 30, 255]
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    manager.set_enabled("capture.permitted", false).unwrap();
    assert!(matches!(
        old.capture_desktop(),
        Err(NianlaiError::PermissionDenied(_))
    ));
    manager.set_enabled("capture.permitted", true).unwrap();
    assert!(matches!(
        old.capture_desktop(),
        Err(NianlaiError::PermissionDenied(_))
    ));
    permitted
        .lock()
        .as_ref()
        .unwrap()
        .capture_desktop()
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn failed_activation_revokes_screen_capture() {
    struct NeverCapture;
    impl nianlai_ext_sdk::HostScreenCapture for NeverCapture {
        fn capture_desktop(&self) -> Result<nianlai_ext_sdk::ScreenSnapshot> {
            panic!("failed activation must never reach the backend");
        }
    }

    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    manager.set_screen_capture_backend(Arc::new(NeverCapture));
    let handle = screen_probe(&mut manager, "capture.rollback", true, true);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let handle = handle.lock().clone().unwrap();
    assert!(matches!(
        handle.capture_desktop(),
        Err(NianlaiError::PermissionDenied(_))
    ));
}

#[test]
fn screen_capture_discards_frame_after_revocation() {
    struct BlockingCapture {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        calls: AtomicUsize,
    }
    impl nianlai_ext_sdk::HostScreenCapture for BlockingCapture {
        fn capture_desktop(&self) -> Result<nianlai_ext_sdk::ScreenSnapshot> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }
            Ok(screen_capture_sample())
        }
    }

    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    manager.set_screen_capture_backend(Arc::new(BlockingCapture {
        entered: entered_tx,
        release: Mutex::new(release_rx),
        calls: AtomicUsize::new(0),
    }));
    let handle = screen_probe(&mut manager, "capture.inflight", true, false);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let old = handle.lock().clone().unwrap();
    let worker = std::thread::spawn(move || old.capture_desktop());
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    manager.set_enabled("capture.inflight", false).unwrap();
    manager.set_enabled("capture.inflight", true).unwrap();
    release_tx.send(()).unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(NianlaiError::PermissionDenied(_))
    ));
    assert_eq!(
        handle
            .lock()
            .as_ref()
            .unwrap()
            .capture_desktop()
            .unwrap()
            .frames()[0]
            .rgba(),
        [10, 20, 30, 255]
    );
}
