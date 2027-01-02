use super::*;

fn open_manager() -> (TempDir, Arc<SqliteAppStorage>, ExtensionManager) {
    let (dir, storage) = open_test_storage();
    let mgr = ExtensionManager::new(Arc::clone(&storage) as Arc<dyn AppStorage>, EventBus::new());
    (dir, storage, mgr)
}

#[test]
fn file_export_checks_permission_and_activation() {
    use nianova_ext_sdk::HostFileExporter;

    type ExportSlot = Arc<Mutex<Option<Arc<dyn HostFileExporter>>>>;

    struct ExportProbe {
        manifest: ExtensionManifest,
        slot: ExportSlot,
    }

    impl NianovaExtension for ExportProbe {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }

        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            *self.slot.lock() = Some(host.file_exporter()?);
            Ok(())
        }

        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    let (dir, _storage, mut manager) = open_manager();
    let mut register_probe = |id, permitted| {
        let extra: &[Permission] = if permitted {
            &[Permission::FileOps]
        } else {
            &[]
        };
        let slot = ExportSlot::default();
        manager
            .register(Box::new(ExportProbe {
                manifest: manifest_with_extra_perms(id, extra),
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
    assert_permission_denied!(original.write_export(&path, b"revoked"));
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    manager.set_enabled("export.permitted", true).unwrap();
    assert_permission_denied!(original.write_export(&path, b"old generation"));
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

    let mut register_clip_probe = |manifest: ExtensionManifest| {
        let captured = Arc::new(Mutex::new(None));
        let reloads = Arc::new(AtomicUsize::new(0));
        mgr.register(Box::new(ClipboardProbeExtension {
            manifest,
            captured: Arc::clone(&captured),
            settings_reloads: Arc::clone(&reloads),
        }))
        .unwrap();
        (captured, reloads)
    };
    let (_no_perm_cap, _) = register_clip_probe(official_manifest_exact(
        "official.noperm",
        &[Permission::Storage],
    ));
    let (captured, reloads) = register_clip_probe(official_manifest_exact(
        "official.withperm",
        &[Permission::ClipboardWrite, Permission::Storage],
    ));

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
    assert_permission_denied!(old_handle.write_text("stale"));

    // Even after re-enabling, the handle from the previous activation remains revoked.
    mgr.set_enabled("official.withperm", true).unwrap();
    assert_permission_denied!(old_handle.write_text("still-stale"));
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
    use nianova_ext_sdk::{HostFileReader, HostNotifier};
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
    impl NianovaExtension for FsProbeExtension {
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
    for (id, cap) in [
        (TEST_CONTEXT_GATE_ID, HostCapability::AdvancedContextMenu),
        ("official.dup-gate", HostCapability::AdvancedContextMenu),
        (TEST_PREVIEW_GATE_ID, HostCapability::PreviewPanel),
    ] {
        mgr.register(Box::new(gate_extension(id, Some(cap))))
            .unwrap();
    }

    let mut register_fs_probe = |manifest: ExtensionManifest| {
        let slots = (
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        );
        mgr.register(Box::new(FsProbeExtension {
            manifest,
            reader: Arc::clone(&slots.0),
            thumbs: Arc::clone(&slots.1),
            notifier: Arc::clone(&slots.2),
        }))
        .unwrap();
        slots
    };
    let _denied_fs = register_fs_probe(official_manifest_exact(
        "official.fs-denied",
        &[Permission::Storage],
    ));
    let (reader_slot, thumb_slot, notifier_slot) = register_fs_probe(official_manifest_exact(
        "official.fs-ok",
        &[Permission::FileRead, Permission::Storage],
    ));

    let preview = |id: &'static str, priority, text: &'static str| -> Arc<dyn PreviewProvider> {
        Arc::new(PrioritizedPreviewProvider { id, priority, text })
    };
    mgr.register(Box::new(MultiPreviewExtension {
        manifest: make_manifest("official.prev_a", ExtensionKind::OfficialExtension),
        providers: vec![
            preview("official.prev_a.low", 0, "base"),
            preview("official.prev_a.high", 10, "override"),
        ],
    }))
    .unwrap();
    let action = |id: &str, label: &str, source: &str, order| ContextActionContribution {
        id: id.into(),
        command_id: id.into(),
        label: label.into(),
        group: ActionGroup::Advanced,
        source_name: source.into(),
        predicate: FilePredicate::Any,
        order,
    };
    mgr.register(Box::new(ActionListExtension {
        manifest: make_manifest("official.acts", ExtensionKind::OfficialExtension),
        actions: vec![
            action("official.acts.first", "B动作", "B来源", 10),
            action("official.acts.second", "A动作", "A来源", 20),
        ],
    }))
    .unwrap();

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let statuses = mgr.list_statuses();
    for (id, needle) in [
        ("official.dup-gate", "already claimed"),
        ("official.fs-denied", "FileRead"),
    ] {
        let st = statuses.iter().find(|s| s.manifest.id == id).unwrap();
        assert!(!st.active);
        assert!(st.last_error.as_deref().unwrap().contains(needle));
    }

    // File reader & thumbnail provider work while active and revoke permanently on deactivation.
    let old_reader = reader_slot.lock().clone().unwrap();
    assert_eq!(old_reader.file_size(&sample).unwrap(), 6);
    let prefix = old_reader.read_prefix(&sample, 4).unwrap();
    assert_eq!(prefix.bytes, b"abcd");
    assert!(prefix.truncated);
    assert!(old_reader.file_size(dir.path()).is_err());

    struct ChunkCase(u64, usize, &'static [u8], Option<u64>, bool, bool);
    let chunk_cases = [
        ChunkCase(0, 4, b"abcd", Some(0), true, false),
        ChunkCase(4, 4, b"ef", Some(4), true, true),
        ChunkCase(0, 0, b"", Some(0), false, false),
        ChunkCase(6, 4, b"", Some(6), true, true),
        ChunkCase(99, 4, b"", None, false, true),
    ];
    for ChunkCase(offset, max, bytes, check_off, check_total, eof) in chunk_cases {
        let c = old_reader.read_chunk(&sample, offset, max).unwrap();
        assert_eq!(c.bytes, bytes, "offset={offset} max={max}");
        if let Some(exp_off) = check_off {
            assert_eq!(c.offset, exp_off);
        }
        if check_total {
            assert_eq!(c.total_size, 6);
        }
        assert_eq!(c.eof, eof, "eof mismatch at offset={offset} max={max}");
    }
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
    assert_permission_denied!(
        old_reader.read_prefix(&sample, 4),
        old_reader.read_chunk(&sample, 0, 4),
        old_thumb.thumbnail_png(&sample, 64),
    );
    old_notifier.notify("muted");
    assert_eq!(*messages.lock(), vec!["hi"]);

    mgr.set_enabled("official.fs-ok", true).unwrap();
    assert_permission_denied!(
        old_reader.file_size(&sample),
        old_thumb.thumbnail_png(&sample, 64),
    );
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
    let action_ids = |m: &ExtensionManager| {
        m.context_actions_for(&txt)
            .1
            .into_iter()
            .map(|a| a.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        action_ids(&mgr),
        vec!["official.acts.first", "official.acts.second"]
    );

    for (sort_mode, expected) in [
        (
            ContextActionSort::Source,
            vec!["official.acts.second", "official.acts.first"],
        ),
        (
            ContextActionSort::Label,
            vec!["official.acts.second", "official.acts.first"],
        ),
    ] {
        mgr.set_context_menu_policy(ContextMenuPolicy {
            pinned_action_ids: Vec::new(),
            sort_mode,
        });
        assert_eq!(action_ids(&mgr), expected);
    }

    // Disabling capability holder hides Advanced actions cleanly.
    mgr.set_enabled(TEST_CONTEXT_GATE_ID, false).unwrap();
    assert!(!mgr.has_capability(HostCapability::AdvancedContextMenu));
    assert!(mgr.context_actions_for(&txt).1.is_empty());
}

#[test]
fn clipboard_least_privilege_generation_revocation_and_subscription_lifecycle() {
    use nianova_ext_sdk::{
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

    #[derive(Clone, Default)]
    struct ClipSlots {
        writer: Arc<Mutex<Option<Arc<dyn HostClipboard>>>>,
        reader: Arc<Mutex<Option<Arc<dyn HostClipboard>>>>,
        storage: Arc<Mutex<Option<Arc<dyn ExtensionStorage>>>>,
        sub: Arc<Mutex<Option<ClipboardSubscription>>>,
        events: Arc<Mutex<Vec<u32>>>,
    }

    struct ClipExt {
        manifest: ExtensionManifest,
        slots: ClipSlots,
        fail_activate: bool,
        hotkey: Option<HotkeyContribution>,
    }
    impl ClipExt {
        fn register(
            mgr: &mut ExtensionManager,
            id: &str,
            permissions: &[Permission],
            fail_activate: bool,
            hotkey: Option<HotkeyContribution>,
        ) -> ClipSlots {
            let ext = Self {
                manifest: official_manifest_exact(id, permissions),
                slots: ClipSlots::default(),
                fail_activate,
                hotkey,
            };
            let slots = ext.slots.clone();
            mgr.register(Box::new(ext)).unwrap();
            slots
        }
    }
    impl NianovaExtension for ClipExt {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }
        fn declared_hotkeys(&self) -> Vec<HotkeyContribution> {
            self.hotkey.iter().cloned().collect()
        }
        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            if let Ok(w) = host.clipboard() {
                *self.slots.writer.lock() = Some(w);
            }
            if let Ok(r) = host.clipboard_reader() {
                *self.slots.reader.lock() = Some(r);
            }
            if !self.manifest.permissions.contains(&Permission::Storage) {
                assert!(matches!(
                    host.storage().get_setting_json("test"),
                    Err(NianovaError::PermissionDenied(_))
                ));
            }
            if let Ok(s) = host.storage_handle() {
                *self.slots.storage.lock() = Some(s);
            }
            if let Some(hk) = &self.hotkey {
                host.register_command(command_contrib(
                    hk.command_id.clone(),
                    "Clip",
                    "",
                    Arc::new(Mutex::new(Vec::new())),
                ))?;
                host.register_hotkey(hk.clone())?;
            }
            if self
                .manifest
                .permissions
                .contains(&Permission::ClipboardRead)
            {
                let events = Arc::clone(&self.slots.events);
                let sub = host.subscribe_clipboard(Arc::new(move |seq| {
                    events.lock().push(seq);
                }))?;
                *self.slots.sub.lock() = Some(sub);
            }
            if self.fail_activate {
                return Err(NianovaError::Other("partial clip failure".into()));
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

    let w = ClipExt::register(
        &mut mgr,
        "official.clip-writer",
        &[Permission::ClipboardWrite],
        false,
        None,
    );
    let r = ClipExt::register(
        &mut mgr,
        "official.clip-reader",
        &[
            Permission::ClipboardRead,
            Permission::Storage,
            Permission::GlobalHotkey,
        ],
        false,
        Some(HotkeyContribution {
            id: "official.clip-reader.toggle".into(),
            command_id: "official.clip-reader.open".into(),
            default_hotkey: HotkeySpec::parse("Alt+V").unwrap(),
            description: "打开剪贴板测试".into(),
        }),
    );
    let f = ClipExt::register(
        &mut mgr,
        "official.clip-flaky",
        &[Permission::ClipboardRead],
        true,
        None,
    );

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    // Flaky activate rolled back and cancelled its subscription immediately even though guard is held.
    assert_eq!(cancels.load(Ordering::SeqCst), 1);
    assert!(f.sub.lock().is_some());
    (callbacks.lock()[1])(100);
    assert!(f.events.lock().is_empty());

    // Least-privilege separation: writer-only cannot read or use storage_handle
    let writer = w.writer.lock().clone().unwrap();
    assert!(w.reader.lock().is_none());
    assert!(w.storage.lock().is_none());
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
    assert_permission_denied!(writer.read_current());
    assert_eq!(writer.sequence_number(), 0);
    assert_eq!(writes.lock().len(), 2);
    assert_eq!(*pastes.lock(), vec![Some(0x1234)]);

    // Least-privilege separation: reader-only cannot write or capture/paste
    let reader = r.reader.lock().clone().unwrap();
    assert!(r.writer.lock().is_none());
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
    assert_permission_denied!(
        reader.write_text("nope"),
        reader.write_payload(&ClipboardPayload::Text("nope".into())),
        reader.paste_to_target(Some(1)),
    );
    assert_eq!(reader.capture_foreground_window(), None);

    let ui_handle = mgr.ui_storage_for("official.clip-reader").unwrap();
    assert!(ui_handle.get_setting_json("test").is_ok());
    assert_permission_denied!(
        mgr.ui_storage_for("official.clip-writer")
            .unwrap()
            .get_setting_json("test"),
    );
    // Active storage handle works
    let store_handle = r.storage.lock().clone().unwrap();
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
    assert_eq!(*r.events.lock(), vec![1]);
    assert_eq!(mgr.hotkeys().list().len(), 1);

    // Deactivate revokes writer, reader, storage_handle, hotkey, and cancels subscription
    // even while old returned ClipboardSubscription guard is still retained.
    mgr.set_enabled("official.clip-writer", false).unwrap();
    assert_permission_denied!(
        writer.write_text("after"),
        writer.write_payload(&ClipboardPayload::Text("after".into())),
        writer.paste_to_target(None),
    );
    assert_eq!(writer.capture_foreground_window(), None);

    mgr.set_enabled("official.clip-reader", false).unwrap();
    assert_eq!(cancels.load(Ordering::SeqCst), 2);
    assert!(mgr.hotkeys().list().is_empty());
    assert_permission_denied!(reader.read_current());
    assert_eq!(reader.sequence_number(), 0);
    let dummy_blob = BlobRef {
        bucket: StorageBucket::Data,
        namespace: "official.clip-reader".into(),
        key: "item.bin".into(),
    };
    assert_permission_denied!(
        store_handle.get_setting_json("k"),
        store_handle.set_setting_json("k", serde_json::json!(1)),
        store_handle.remove_setting("k"),
        store_handle.put_blob(ExtBlobBucket::Data, "x.bin", b"x"),
        store_handle.get_blob(&dummy_blob),
        store_handle.delete_blob(&dummy_blob),
    );
    reader_cb(2);
    assert_eq!(*r.events.lock(), vec![1]);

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
    assert_permission_denied!(reader.read_current(), store_handle.get_setting_json("k"));
    reader_cb(3);
    let fresh_cb = Arc::clone(&callbacks.lock()[2]);
    fresh_cb(4);
    assert_eq!(*r.events.lock(), vec![1, 4]);

    // Dropping the caller's returned ClipboardSubscription immediately cancels the underlying OS subscription.
    let held_sub = r.sub.lock().take().unwrap();
    drop(held_sub);
    assert_eq!(cancels.load(Ordering::SeqCst), 3);
    assert_permission_denied!(ui_handle.get_setting_json("test"));
}

#[test]
fn undeclared_global_hotkey_rolls_back_the_staged_command() {
    let (_dir, _storage, mut mgr) = open_manager();
    let id = "official.denied";
    mgr.register(Box::new(FullContractExtension {
        manifest: official_manifest_exact(id, &[]),
        hotkey: HotkeySpec::parse("Alt+S").unwrap(),
        calls: Default::default(),
        deactivate_count: Default::default(),
    }))
    .unwrap();
    assert!(matches!(
        mgr.set_enabled(id, true),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(!mgr.is_active(id));
    assert!(mgr.hotkeys().list().is_empty());
    assert!(mgr.execute_command("official.denied.run", None).is_err());
}

struct ScreenProbe {
    manifest: ExtensionManifest,
    handle: Arc<Mutex<Option<Arc<dyn nianova_ext_sdk::HostScreenCapture>>>>,
    fail_activation: bool,
}

impl NianovaExtension for ScreenProbe {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        *self.handle.lock() = Some(host.screen_capture()?);
        if self.fail_activation {
            return Err(NianovaError::Platform(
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
) -> Arc<Mutex<Option<Arc<dyn nianova_ext_sdk::HostScreenCapture>>>> {
    let extra: &[Permission] = if permitted {
        &[Permission::ScreenCapture]
    } else {
        &[]
    };
    let handle = Arc::new(Mutex::new(None));
    manager
        .register(Box::new(ScreenProbe {
            manifest: manifest_with_extra_perms(id, extra),
            handle: Arc::clone(&handle),
            fail_activation,
        }))
        .unwrap();
    handle
}

fn screen_capture_sample() -> nianova_ext_sdk::ScreenSnapshot {
    use nianova_ext_sdk::{ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot};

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
    impl nianova_ext_sdk::HostScreenCapture for CountingCapture {
        fn capture_desktop(&self) -> Result<nianova_ext_sdk::ScreenSnapshot> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(screen_capture_sample())
        }
    }

    let (_dir, _storage, mut manager) = open_manager();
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
    assert_permission_denied!(old.capture_desktop());
    manager.set_enabled("capture.permitted", true).unwrap();
    assert_permission_denied!(old.capture_desktop());
    permitted
        .lock()
        .as_ref()
        .unwrap()
        .capture_desktop()
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn window_region_detection_forwards_only_during_its_activation() {
    use nianova_ext_sdk::{HostScreenCapture, ScreenRect, ScreenSnapshot};

    struct RegionProbe(Arc<Mutex<Vec<(u64, ScreenRect)>>>, ScreenRect);
    impl HostScreenCapture for RegionProbe {
        fn capture_desktop(&self) -> Result<ScreenSnapshot> {
            panic!("region detection should use its dedicated host method");
        }

        fn detect_window_regions(&self, id: u64, bounds: ScreenRect) -> Result<Vec<ScreenRect>> {
            self.0.lock().push((id, bounds));
            Ok(vec![self.1])
        }
    }

    let (_dir, _storage, mut manager) = open_manager();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let bounds = ScreenRect {
        x: -100,
        y: 10,
        width: 160,
        height: 120,
    };
    let pane = ScreenRect {
        width: 40,
        height: 30,
        ..bounds
    };
    manager.set_screen_capture_backend(Arc::new(RegionProbe(Arc::clone(&calls), pane)));
    let id = "capture.window-regions";
    let handle = screen_probe(&mut manager, id, true, false);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let old = handle.lock().clone().unwrap();
    assert_eq!(old.detect_window_regions(71, bounds).unwrap(), [pane]);
    manager.set_enabled(id, false).unwrap();
    assert_permission_denied!(old.detect_window_regions(72, bounds));
    manager.set_enabled(id, true).unwrap();
    assert_permission_denied!(old.detect_window_regions(73, bounds));
    let current = handle.lock().clone().unwrap();
    assert_eq!(current.detect_window_regions(74, bounds).unwrap(), [pane]);
    assert_eq!(*calls.lock(), [(71, bounds), (74, bounds)]);
}

#[test]
fn staged_probe_and_scroll_status_discard_inflight_results_across_reactivation() {
    use nianova_ext_sdk::{
        HostScreenCapture, ScreenPoint, ScreenRect, ScreenSnapshot, ScrollTargetStatus,
        WindowRegion, WindowRegionKind, WindowRegionStage,
    };
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    use std::time::Duration;

    struct Backend {
        entered: SyncSender<()>,
        resume: Mutex<Receiver<()>>,
        calls: AtomicUsize,
    }

    impl HostScreenCapture for Backend {
        fn capture_desktop(&self) -> Result<ScreenSnapshot> {
            panic!("the status and probe paths are read-only");
        }

        fn probe_window_regions(
            &self,
            id: u64,
            bounds: ScreenRect,
            point: ScreenPoint,
            stage: WindowRegionStage,
        ) -> Result<Vec<WindowRegion>> {
            assert_eq!(id, 93);
            assert_eq!(point, ScreenPoint { x: -770, y: 140 });
            assert_eq!(stage, WindowRegionStage::Accessibility);
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.send(()).unwrap();
            self.resume
                .lock()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(vec![WindowRegion {
                bounds,
                kind: WindowRegionKind::Document,
                depth: 5,
                scrollable: Some(true),
            }])
        }

        fn scroll_target_status(&self, id: u64, _: ScreenRect) -> Result<ScrollTargetStatus> {
            assert_eq!(id, 93);
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.send(()).unwrap();
            self.resume
                .lock()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(ScrollTargetStatus::Outside)
        }

        fn scroll_wheel_at(&self, _: ScreenPoint, _: i32) -> Result<()> {
            panic!("checking the target must not inject input");
        }
    }

    let (_dir, _storage, mut manager) = open_manager();
    let (entered, wait_entered) = sync_channel(1);
    let (resume, wait_resume) = sync_channel(1);
    let backend = Arc::new(Backend {
        entered,
        resume: Mutex::new(wait_resume),
        calls: AtomicUsize::new(0),
    });
    manager.set_screen_capture_backend(backend.clone());
    let id = "capture.staged-probe";
    let denied = screen_probe(&mut manager, "capture.staged-denied", false, false);
    let handle = screen_probe(&mut manager, id, true, false);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(denied.lock().is_none());
    let bounds = ScreenRect {
        x: -1000,
        y: -80,
        width: 900,
        height: 700,
    };
    let point = ScreenPoint { x: -770, y: 140 };
    let stage = WindowRegionStage::Accessibility;
    let old = handle.lock().clone().unwrap();
    let in_flight = {
        let old = old.clone();
        std::thread::spawn(move || old.probe_window_regions(93, bounds, point, stage))
    };
    wait_entered.recv_timeout(Duration::from_secs(5)).unwrap();
    manager.set_enabled(id, false).unwrap();
    manager.set_enabled(id, true).unwrap();
    resume.send(()).unwrap();
    assert_permission_denied!(in_flight.join().unwrap());
    assert_permission_denied!(old.scroll_target_status(93, bounds));
    assert_permission_denied!(old.probe_window_regions(93, bounds, point, stage));

    let current = handle.lock().clone().unwrap();
    let in_flight = {
        let current = current.clone();
        std::thread::spawn(move || current.scroll_target_status(93, bounds))
    };
    wait_entered.recv_timeout(Duration::from_secs(5)).unwrap();
    manager.set_enabled(id, false).unwrap();
    manager.set_enabled(id, true).unwrap();
    resume.send(()).unwrap();
    assert_permission_denied!(in_flight.join().unwrap());
    assert_permission_denied!(current.scroll_target_status(93, bounds));
    let latest = handle.lock().clone().unwrap();
    resume.send(()).unwrap();
    assert_eq!(
        latest.scroll_target_status(93, bounds).unwrap(),
        ScrollTargetStatus::Outside
    );
    wait_entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[test]
fn region_capture_and_wheel_are_revoked_with_activation_generation() {
    use nianova_ext_sdk::capture::RegionScroll;
    use nianova_ext_sdk::{
        CapturedRegionFrame, HostRegionCaptureSession, HostScreenCapture, ScreenPoint, ScreenRect,
        ScreenSnapshot,
    };

    #[derive(Default)]
    struct Calls {
        starts: AtomicUsize,
        frames: AtomicUsize,
        wheels: AtomicUsize,
        resets: AtomicUsize,
        targeted: AtomicUsize,
    }

    struct Capture(Arc<Calls>);
    struct Session(Arc<Calls>, ScreenRect);
    impl HostRegionCaptureSession for Session {
        fn grab_frame(&mut self) -> Result<CapturedRegionFrame> {
            self.0.frames.fetch_add(1, Ordering::SeqCst);
            CapturedRegionFrame::new(self.1, vec![10, 20, 30, 255])
        }

        fn next_frame(&mut self, wait: std::time::Duration) -> Result<Option<CapturedRegionFrame>> {
            assert_eq!(wait, std::time::Duration::from_millis(17));
            self.grab_frame().map(Some)
        }

        fn reset_stream(&mut self, streaming: bool) -> Result<()> {
            assert!(!streaming);
            self.0.resets.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    impl HostScreenCapture for Capture {
        fn capture_desktop(&self) -> Result<ScreenSnapshot> {
            panic!("region capture must use the region backend");
        }

        fn start_region_session(
            &self,
            monitor: u64,
            region: ScreenRect,
        ) -> Result<Box<dyn HostRegionCaptureSession>> {
            assert_eq!(monitor, 9);
            self.0.starts.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Session(Arc::clone(&self.0), region)))
        }

        fn scroll_wheel_at(&self, point: ScreenPoint, delta: i32) -> Result<()> {
            assert_eq!(point, ScreenPoint { x: -3, y: 7 });
            assert_eq!(delta, -120);
            self.0.wheels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn scroll_region(
            &self,
            window: u64,
            region: ScreenRect,
            delta: i32,
            current: Arc<dyn Fn() -> bool + Send + Sync>,
        ) -> Result<RegionScroll> {
            assert_eq!((window, region.x, region.y, delta), (42, -3, 7, -30));
            self.0.targeted.fetch_add(1, Ordering::SeqCst);
            Ok(if current() {
                RegionScroll::AtEnd
            } else {
                RegionScroll::OutsideTarget
            })
        }
    }

    let (_dir, _storage, mut manager) = open_manager();
    let calls = Arc::new(Calls::default());
    manager.set_screen_capture_backend(Arc::new(Capture(Arc::clone(&calls))));
    let denied = screen_probe(&mut manager, "region.denied", false, false);
    let granted = screen_probe(&mut manager, "region.granted", true, false);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(denied.lock().is_none());
    assert!(manager.list_statuses().iter().any(|status| {
        status
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("ScreenCapture"))
    }));

    let region = ScreenRect {
        x: -3,
        y: 7,
        width: 1,
        height: 1,
    };
    let point = ScreenPoint { x: -3, y: 7 };
    let backend = granted.lock().clone().unwrap();
    let mut session = backend.start_region_session(9, region).unwrap();
    assert_eq!(session.grab_frame().unwrap().bounds(), region);
    let timeout = std::time::Duration::from_millis(17);
    assert_eq!(
        session.next_frame(timeout).unwrap().unwrap().bounds(),
        region
    );
    session.reset_stream(false).unwrap();
    backend.scroll_wheel_at(point, -120).unwrap();
    assert_eq!(
        backend
            .scroll_region(42, region, -30, Arc::new(|| true))
            .unwrap(),
        RegionScroll::AtEnd
    );
    assert_eq!(
        backend
            .scroll_region(42, region, -30, Arc::new(|| false))
            .unwrap(),
        RegionScroll::OutsideTarget
    );

    manager.set_enabled("region.granted", false).unwrap();
    assert_permission_denied!(session.grab_frame());
    assert_permission_denied!(session.next_frame(timeout));
    assert_permission_denied!(session.reset_stream(true));
    assert_permission_denied!(backend.scroll_region(42, region, -30, Arc::new(|| true)));
    assert_permission_denied!(backend.scroll_wheel_at(point, -120));
    assert_permission_denied!(backend.start_region_session(9, region));
    assert_eq!(calls.starts.load(Ordering::SeqCst), 1);
    assert_eq!(calls.frames.load(Ordering::SeqCst), 2);
    assert_eq!(calls.wheels.load(Ordering::SeqCst), 1);
    assert_eq!(calls.resets.load(Ordering::SeqCst), 1);
    assert_eq!(calls.targeted.load(Ordering::SeqCst), 2);

    manager.set_enabled("region.granted", true).unwrap();
    assert_permission_denied!(session.grab_frame());
    assert_permission_denied!(session.next_frame(timeout));
    assert_permission_denied!(session.reset_stream(true));
    assert_permission_denied!(backend.scroll_region(42, region, -30, Arc::new(|| true)));
    assert_permission_denied!(backend.scroll_wheel_at(point, -120));
    let new_backend = granted.lock().clone().unwrap();
    let mut new_session = new_backend.start_region_session(9, region).unwrap();
    assert_eq!(new_session.grab_frame().unwrap().rgba(), [10, 20, 30, 255]);
    new_backend.scroll_wheel_at(point, -120).unwrap();
    assert_eq!(
        new_backend
            .scroll_region(42, region, -30, Arc::new(|| true))
            .unwrap(),
        RegionScroll::AtEnd
    );
    assert_eq!(calls.starts.load(Ordering::SeqCst), 2);
    assert_eq!(calls.frames.load(Ordering::SeqCst), 3);
    assert_eq!(calls.wheels.load(Ordering::SeqCst), 2);
    assert_eq!(calls.resets.load(Ordering::SeqCst), 1);
    assert_eq!(calls.targeted.load(Ordering::SeqCst), 3);
}

#[test]
fn failed_activation_revokes_screen_capture() {
    struct NeverCapture;
    impl nianova_ext_sdk::HostScreenCapture for NeverCapture {
        fn capture_desktop(&self) -> Result<nianova_ext_sdk::ScreenSnapshot> {
            panic!("failed activation must never reach the backend");
        }
    }

    let (_dir, _storage, mut manager) = open_manager();
    manager.set_screen_capture_backend(Arc::new(NeverCapture));
    let handle = screen_probe(&mut manager, "capture.rollback", true, true);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let handle = handle.lock().clone().unwrap();
    assert_permission_denied!(handle.capture_desktop());
}

#[test]
fn screen_capture_discards_frame_after_revocation() {
    struct BlockingCapture {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        calls: AtomicUsize,
    }
    impl nianova_ext_sdk::HostScreenCapture for BlockingCapture {
        fn capture_desktop(&self) -> Result<nianova_ext_sdk::ScreenSnapshot> {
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

    let (_dir, _storage, mut manager) = open_manager();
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
    assert_permission_denied!(worker.join().unwrap());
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
