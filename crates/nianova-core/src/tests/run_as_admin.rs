use super::*;

fn file_entry(name: &str, ext: &str, is_dir: bool) -> FileEntry {
    FileEntry {
        id: 1,
        name: name.into(),
        path: format!(r"C:\dir\{name}"),
        parent_dir: r"C:\dir".into(),
        extension: ext.into(),
        category: FileCategory::from_extension(ext, is_dir),
        size_bytes: 0,
        modified_ts: 0,
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

#[test]
fn core_context_actions_includes_run_as_admin_with_expected_metadata() {
    let actions = core_context_actions();
    assert_eq!(actions.len(), 6);
    let admin = actions
        .iter()
        .find(|a| a.id == CMD_FILE_RUN_AS_ADMIN)
        .expect("CMD_FILE_RUN_AS_ADMIN must be present");
    assert_eq!(admin.command_id, CMD_FILE_RUN_AS_ADMIN);
    assert_eq!(admin.label, "以管理员身份运行");
    assert_eq!(admin.group, ActionGroup::Core);
    assert_eq!(admin.source_name, "核心");
    assert_eq!(admin.order, 15);

    for (name, ext, is_dir, expected) in [
        ("a.exe", "exe", false, true),
        ("a.EXE", "EXE", false, true),
        ("a.lnk", "lnk", false, true),
        ("a.LNK", "LNK", false, true),
        ("a.txt", "txt", false, false),
        ("a.msi", "msi", false, false),
        ("a.bat", "bat", false, false),
        ("dir", "", true, false),
        ("fake_dir.exe", "exe", true, false),
    ] {
        assert_eq!(
            admin.predicate.matches(&file_entry(name, ext, is_dir)),
            expected,
            "predicate mismatch for {name}"
        );
    }
}

#[test]
fn resolved_core_actions_counts_match_executable_filtering() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(CoreExtension::new())).unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let expected_exe = [
        CMD_FILE_OPEN,
        CMD_FILE_RUN_AS_ADMIN,
        CMD_FILE_REVEAL,
        CMD_FILE_COPY_PATH,
        CMD_FILE_RENAME,
        CMD_FILE_DELETE,
    ];
    for entry in [
        file_entry("a.exe", "exe", false),
        file_entry("a.EXE", "EXE", false),
        file_entry("a.lnk", "lnk", false),
    ] {
        let (core, pinned, grouped) = mgr.resolved_context_actions_for(&entry);
        assert!(pinned.is_empty() && grouped.is_empty());
        let ids: Vec<&str> = core.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, expected_exe);
        assert_eq!(core.len(), 6);
    }

    let expected_plain = [
        CMD_FILE_OPEN,
        CMD_FILE_REVEAL,
        CMD_FILE_COPY_PATH,
        CMD_FILE_RENAME,
        CMD_FILE_DELETE,
    ];
    for entry in [
        file_entry("notes.txt", "txt", false),
        file_entry("folder", "", true),
        file_entry("dir.exe", "exe", true),
    ] {
        let (core, _, _) = mgr.resolved_context_actions_for(&entry);
        let ids: Vec<&str> = core.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, expected_plain);
        assert_eq!(core.len(), 5);
        assert!(!core.iter().any(|a| a.label == "以管理员身份运行"));
    }
}

#[test]
fn core_command_registers_and_dispatches_run_as_admin() {
    let (_dir, storage) = open_test_storage();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let calls_for_cb = calls.clone();
    let handler: CoreCommandCallback = Arc::new(move |cmd, payload| {
        calls_for_cb
            .lock()
            .push((cmd.to_owned(), payload.map(str::to_owned)));
        Ok(())
    });
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(CoreExtension::with_handler(handler)))
        .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    mgr.execute_command(CMD_FILE_RUN_AS_ADMIN, Some(r"C:\dir\tool.exe"))
        .unwrap();
    assert_eq!(
        &*calls.lock(),
        &[(
            CMD_FILE_RUN_AS_ADMIN.to_owned(),
            Some(r"C:\dir\tool.exe".to_owned())
        )]
    );
}
