use nianova_index::{
    ExclusionRule, ExclusionRuleKind, HybridIndexEngine, IndexMode, exclusion_config_to_dto,
};
use std::sync::mpsc;
use std::time::Instant;
use tempfile::TempDir;

use super::*;

#[test]
fn extract_windows_drive_root_parses_standard_and_extended_paths() {
    assert_eq!(extract_windows_drive_root(r"d:\Docs"), Some("D:\\".into()));
    assert_eq!(
        extract_windows_drive_root(r"c:/Work/a"),
        Some("C:\\".into())
    );
    assert_eq!(extract_windows_drive_root(r"e:"), Some("E:\\".into()));
    assert_eq!(
        extract_windows_drive_root(r"\\?\F:\Projects"),
        Some("F:\\".into())
    );
    assert_eq!(extract_windows_drive_root(r"\\server\share"), None);
    assert_eq!(extract_windows_drive_root(r"\\?\UNC\server\share"), None);
    assert_eq!(extract_windows_drive_root("/tmp/docs"), None);
    assert_eq!(extract_windows_drive_root("relative"), None);
}

#[test]
fn split_roots_groups_case_insensitively_by_volume() {
    let roots = vec![
        PathBuf::from(r"d:\Docs"),
        PathBuf::from(r"c:\Users"),
        PathBuf::from(r"D:\Projects"),
        PathBuf::from(r"\\server\share"),
    ];
    let groups = split_roots_by_volume(&roots);
    if cfg!(windows) {
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].0.as_deref(), Some("D:\\"));
        assert_eq!(groups[0].1.len(), 2);
        assert_eq!(groups[1].0.as_deref(), Some("C:\\"));
        assert_eq!(groups[2].0, None);
    } else {
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, None);
        assert_eq!(groups[0].1.len(), 4);
    }
}

#[test]
fn merge_scored_hits_dedups_and_decrements_counts() {
    let entry = nianova_ext_sdk::FileEntry {
        id: 1,
        name: "report.docx".into(),
        path: r"D:\Docs\report.docx".into(),
        parent_dir: r"D:\Docs".into(),
        extension: "docx".into(),
        category: FileCategory::Document,
        size_bytes: 100,
        modified_ts: 1,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    };
    let item_a = SearchResultItem {
        id: "file:1".into(),
        title: "report.docx".into(),
        subtitle: r"D:\Docs".into(),
        kind_label: "文档".into(),
        icon_key: None,
        file_entry: Some(entry.clone()),
        command_id: None,
        payload: None,
        score: 500,
        is_top_row: false,
        source_name: "index".into(),
    };
    let mut item_b = item_a.clone();
    item_b.id = "file:2".into();
    let mut c1 = CategoryCounts::default();
    c1.inc(FileCategory::Document);
    let mut c2 = CategoryCounts::default();
    c2.inc(FileCategory::Document);

    let (hits, merged_counts) =
        merge_scored_hits(vec![(item_a, 500)], c1, vec![(item_b, 900)], c2, 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].score, 900);
    assert_eq!(merged_counts.all, 1);
    assert_eq!(merged_counts.document, 1);
}

pub(super) struct RebuildGate {
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

impl RebuildGate {
    pub(super) fn block(self) {
        self.entered.send(()).unwrap();
        self.resume.recv_timeout(Duration::from_secs(10)).unwrap();
    }
}

fn gate(state: &IndexdState) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, wait) = mpsc::channel();
    let (resume, rx) = mpsc::channel();
    *state.rebuild_gate.lock() = Some(RebuildGate {
        entered,
        resume: rx,
    });
    (wait, resume)
}

fn wait_until(label: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn start(pipe_name: &str) -> IndexdHandle {
    IndexdServer::bind(IndexdConfig {
        pipe_name: pipe_name.to_owned(),
        allowed_sid: None,
    })
    .unwrap()
    .start_background()
    .unwrap()
}

fn fixture() -> (String, IndexdHandle) {
    static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);
    let name = format!(
        "nianova.indexd.test.{}.{}",
        std::process::id(),
        PIPE_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let server = start(&name);
    (name, server)
}

fn connect(name: &str) -> PlatformIpcStream {
    let stream = PlatformIpcStream::connect(name, 2_000).unwrap();
    stream.set_io_timeout(Some(CLIENT_IO_TIMEOUT)).unwrap();
    stream
}

fn request(client: &mut PlatformIpcStream, req: IndexRequest) -> IndexResponse {
    write_frame(client, &req).unwrap();
    read_frame(client).unwrap()
}

fn config() -> ExclusionConfig {
    ExclusionConfig {
        rules: Vec::new(),
        exclude_hidden: false,
        exclude_system: true,
        max_file_size_bytes: None,
    }
}

fn scanned_engine(name: &str, tmp: &TempDir) -> HybridIndexEngine {
    std::fs::write(tmp.path().join("季度报告.docx"), b"report").unwrap();
    std::fs::write(tmp.path().join("notes.txt"), b"notes").unwrap();
    std::fs::write(tmp.path().join("temp.log"), b"log").unwrap();
    let engine = HybridIndexEngine::with_intervals(
        config(),
        Some(name.to_owned()),
        Duration::from_millis(100),
        Duration::from_millis(150),
        Duration::from_millis(300),
    )
    .unwrap();
    engine.start_full_scan(vec![tmp.path().to_path_buf()]);
    wait_until("connected scan", || {
        let stats = engine.stats();
        stats.mode == IndexMode::ServiceConnected
            && !stats.is_scanning
            && stats.file_count >= 3
            && !engine.volume_statuses().is_empty()
    });
    assert_eq!(engine.service_version().as_deref(), Some(SERVICE_VERSION));
    engine
}

fn titles(engine: &HybridIndexEngine, query: &str) -> Vec<String> {
    engine
        .search(
            query,
            FileCategory::All,
            20,
            &HashMap::new(),
            engine.next_query_gen(),
        )
        .unwrap()
        .0
        .into_iter()
        .map(|hit| hit.title)
        .collect()
}

#[test]
fn malformed_frame_disconnects_only_the_bad_client() {
    use std::io::Write;
    let (name, _server) = fixture();
    let mut bad = connect(&name);
    bad.write_all(b"BAD!xxxxxx").unwrap();
    bad.flush().unwrap();
    assert!(matches!(
        std::io::Read::read(&mut bad, &mut [0; 16]),
        Ok(0) | Err(_)
    ));
    drop(bad);
    assert!(matches!(
        request(&mut connect(&name), IndexRequest::Ping),
        IndexResponse::Pong { .. }
    ));
}

#[test]
fn hybrid_query_combines_pinyin_and_local_apps() {
    use nianova_ext_sdk::FileEntry;
    let tmp = TempDir::new().unwrap();
    let (name, _server) = fixture();
    let engine = scanned_engine(&name, &tmp);
    let fake_app = FileEntry {
        id: 0,
        name: "DemoApp.exe".into(),
        path: r"C:\Apps\DemoApp.exe".into(),
        parent_dir: r"C:\Apps".into(),
        extension: "exe".into(),
        category: FileCategory::App,
        size_bytes: 1024,
        modified_ts: 1_766_000_000,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    };

    engine.set_apps(vec![fake_app]);
    assert!(titles(&engine, "jidubaogao").contains(&"季度报告.docx".to_owned()));
    assert!(titles(&engine, "").contains(&"DemoApp.exe".to_owned()));
    engine.stop();
}

#[test]
fn hybrid_exclusions_and_pause_round_trip() {
    let tmp = TempDir::new().unwrap();
    let (name, _server) = fixture();
    let engine = scanned_engine(&name, &tmp);
    assert!(titles(&engine, "temp.log").contains(&"temp.log".to_owned()));
    let mut tighter = config();
    tighter.rules.push(ExclusionRule {
        id: "exclude-log".into(),
        kind: ExclusionRuleKind::Extension,
        pattern: "log".into(),
        enabled: true,
        source_pack: None,
    });
    let diff = engine.apply_exclusion_config(tighter).unwrap();
    assert!(diff.has_additions);
    assert_eq!(diff.newly_excluded_count, 1);

    assert!(titles(&engine, "temp.log").is_empty());
    engine.set_paused(true);
    assert_eq!(engine.stats().mode, IndexMode::Paused);
    engine.set_paused(false);
    assert_eq!(engine.stats().mode, IndexMode::ServiceConnected);
    assert!(titles(&engine, "notes.txt").contains(&"notes.txt".to_owned()));
    engine.stop();
}

#[test]
fn hybrid_reconnects_after_fallback() {
    let tmp = TempDir::new().unwrap();
    let (name, server) = fixture();
    let engine = scanned_engine(&name, &tmp);
    let transitions = Arc::new(AtomicUsize::new(0));
    let monitor = Arc::clone(&transitions);
    engine.set_status_callback(Arc::new(move || {
        monitor.fetch_add(1, Ordering::AcqRel);
    }));
    drop(server);
    wait_until("directory fallback", || {
        let stats = engine.stats();
        stats.mode == IndexMode::FallbackDirIndex
            && !stats.is_scanning
            && stats.file_count >= 3
            && transitions.load(Ordering::Acquire) > 0
    });
    assert!(titles(&engine, "jidubaogao").contains(&"季度报告.docx".to_owned()));
    let _restarted = start(&name);
    wait_until("reconnect", || {
        engine.stats().mode == IndexMode::ServiceConnected
    });
    engine.stop();
}

#[test]
fn validate_index_root_rejects_unc_device_and_relative_paths() {
    for bad in [
        "",
        "   ",
        "relative\\dir",
        r"\\server\share",
        r"\\?\UNC\server\share",
        r"\\.\COM1",
        r"\\?\Volume{abc}\",
        "D:",
        "C:\0bad",
    ] {
        assert!(
            validate_index_root(bad).is_err(),
            "expected validate_index_root to reject {bad:?}"
        );
    }

    if cfg!(windows) {
        assert_eq!(validate_index_root(r"D:\").unwrap(), PathBuf::from(r"D:\"));
        assert_eq!(
            validate_index_root(r"D:\Work").unwrap(),
            PathBuf::from(r"D:\Work")
        );
        assert_eq!(
            validate_index_root(r"\\?\D:\Work").unwrap(),
            PathBuf::from(r"\\?\D:\Work")
        );
    }
}

#[test]
fn query_with_usize_max_limit_is_clamped_safely() {
    let (name, server) = fixture();
    let state = &server.server.state;
    state
        .volumes
        .write()
        .usn_volumes
        .insert("mock".into(), Vec::new());
    {
        let mut store = state.usn_store.write();
        for i in 0..=MAX_QUERY_LIMIT {
            store.insert_file(
                nianova_index::NO_PARENT,
                &format!("notes{i}.txt"),
                "txt",
                FileCategory::Document,
                0,
                0,
                false,
                false,
            );
        }
    }
    let resp = request(
        &mut connect(&name),
        IndexRequest::Query {
            request_id: 7,
            query: "notes".into(),
            category: FileCategory::All,
            limit: usize::MAX,
            mru_boost: Vec::new(),
        },
    );
    let IndexResponse::QueryResult {
        request_id,
        hits,
        counts,
    } = resp
    else {
        panic!("expected query result");
    };
    assert_eq!(request_id, 7);
    assert_eq!(hits.len(), MAX_QUERY_LIMIT);
    assert_eq!(counts.all, MAX_QUERY_LIMIT + 1);
}

#[test]
fn ipc_rejects_invalid_and_oversized_root_lists() {
    let (name, _server) = fixture();
    let mut client = connect(&name);
    for (roots, expected) in [
        (vec![r"\\server\share".into()], "invalid_root"),
        (
            (0..=MAX_ROOTS).map(|i| format!(r"C:\r{i}")).collect(),
            "too_many_roots",
        ),
    ] {
        let response = request(&mut client, IndexRequest::SetRoots { roots });
        assert!(matches!(response, IndexResponse::Error { ref code, .. } if code == expected));
    }
}

#[test]
fn stop_during_active_rebuild_does_not_hang_or_restart_scan() {
    let tmp = TempDir::new().unwrap();
    let (name, mut server) = fixture();
    let state = Arc::clone(&server.server.state);
    let (entered, resume) = gate(&state);
    let mut client = connect(&name);
    assert_eq!(
        request(
            &mut client,
            IndexRequest::SetRoots {
                roots: vec![tmp.path().to_string_lossy().into_owned()]
            }
        ),
        IndexResponse::Ack
    );
    drop(client);
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(state.active_rebuilds.load(Ordering::Acquire), 1);
    let (done, stopped) = mpsc::channel();
    let shutdown = std::thread::spawn(move || {
        server.stop();
        done.send(()).unwrap();
    });
    wait_until("stop signal", || state.stop_flag.load(Ordering::Acquire));
    resume.send(()).unwrap();
    stopped.recv_timeout(Duration::from_secs(6)).unwrap();
    shutdown.join().unwrap();
    assert_eq!(state.active_rebuilds.load(Ordering::Acquire), 0);
    assert!(!state.fallback_engine.stats().is_scanning);
    assert!(state.volumes.read().statuses.is_empty());
}

#[test]
fn idempotent_set_roots_and_exclusions_do_not_rebuild_and_status_matches() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("alpha.txt"), b"alpha").unwrap();
    std::fs::write(tmp.path().join("beta.txt"), b"beta").unwrap();
    let root = tmp.path().to_string_lossy().into_owned();
    let (name, server) = fixture();
    let mut client = connect(&name);
    let roots = || IndexRequest::SetRoots {
        roots: vec![root.clone()],
    };
    assert_eq!(request(&mut client, roots()), IndexResponse::Ack);
    wait_until(
        "initial scan",
        || matches!(request(&mut client, IndexRequest::GetStatus), IndexResponse::Status(s) if !s.is_scanning && s.file_count >= 2),
    );
    let initial_status = server.server.state.status_snapshot();
    let initial_rebuilds = server.server.state.rebuild_count.load(Ordering::Acquire);
    assert_eq!(initial_rebuilds, 1);

    for _ in 0..2 {
        assert_eq!(request(&mut client, roots()), IndexResponse::Ack);
        assert_eq!(
            request(
                &mut client,
                IndexRequest::SetExclusions {
                    config: exclusion_config_to_dto(&config())
                }
            ),
            IndexResponse::ExclusionsApplied(RuleDiffDto {
                has_additions: false,
                has_removals: false,
                needs_full_rescan: false,
                removed_dirs: Vec::new(),
                newly_excluded_count: 0,
            })
        );
    }

    let state = &server.server.state;
    assert_eq!(state.rebuild_gen.load(Ordering::Acquire), 1);
    assert_eq!(state.status_snapshot(), initial_status);
    assert_eq!(
        request(&mut client, IndexRequest::TriggerRescan),
        IndexResponse::Ack
    );
    wait_until("rescan", || {
        state.rebuild_count.load(Ordering::Acquire) > initial_rebuilds
            && !state.status_snapshot().is_scanning
    });
    assert_eq!(
        state.rebuild_count.load(Ordering::Acquire),
        initial_rebuilds + 1
    );
}

#[test]
fn incremental_remote_local_parity() {
    let tmp = TempDir::new().unwrap();
    let root_a = tmp.path().join("first");
    let root_b = tmp.path().join("second");
    for (root, name) in [(&root_a, "alpha.txt"), (&root_b, "beta.txt")] {
        std::fs::create_dir(root).unwrap();
        std::fs::write(root.join(name), b"valid").unwrap();
    }
    let service = Arc::new(IndexdState::new().unwrap());
    let local = FallbackIndexEngine::new(config()).unwrap();
    for roots in [
        vec![root_a.clone()],
        vec![root_a, root_b.clone()],
        vec![root_b],
    ] {
        service.apply_roots(roots.clone());
        local.apply_roots(roots.clone());
        wait_until("both backends ready", || {
            !local.stats().is_scanning && !service.status_snapshot().is_scanning
        });
        let mut serial = Vec::new();
        let mut remote = Vec::new();
        for query in ["alpha.txt", "beta.txt"] {
            serial.extend(
                local
                    .search(
                        query,
                        FileCategory::Document,
                        10,
                        &HashMap::new(),
                        local.next_query_gen(),
                    )
                    .unwrap()
                    .0
                    .into_iter()
                    .map(|hit| hit.title),
            );
            remote.extend(
                service
                    .execute_query(query, FileCategory::Document, 10, vec![])
                    .0
                    .into_iter()
                    .map(|hit| hit.item.title),
            );
        }
        assert_eq!(serial, remote);
        assert_eq!(local.stats().file_count, roots.len());
        assert_eq!(service.status_snapshot().file_count, roots.len());
    }
    service.stop_all();
}

#[cfg(windows)]
fn incremental_service_fixture() -> Arc<IndexdState> {
    let state = Arc::new(IndexdState::new().unwrap());
    let roots = [PathBuf::from(r"R:\documents"), PathBuf::from(r"S:\work")];
    *state.roots.write() = roots.to_vec();
    for (root, name) in roots.iter().zip(["alpha.txt", "beta.txt"]) {
        let volume = extract_windows_drive_root(&root.to_string_lossy()).unwrap();
        let mut store = state.usn_store.write();
        let parent = {
            let volume_dir = store.insert_dir(nianova_index::NO_PARENT, &volume, false, false);
            store.insert_dir(
                volume_dir,
                &root.file_name().unwrap().to_string_lossy(),
                false,
                false,
            )
        };
        store.insert_file(
            parent,
            name,
            "txt",
            FileCategory::Document,
            0,
            0,
            false,
            false,
        );
        state.store_usn_counts(store.file_count(), store.dir_count());
        let mut layout = state.volumes.write();
        layout
            .usn_volumes
            .insert(volume.clone(), vec![root.clone()]);
        layout
            .statuses
            .push(VolumeBackendStatusDto::UsnMft { volume });
    }
    state
}

#[cfg(windows)]
fn set_service_roots(state: &Arc<IndexdState>, roots: &[&str]) {
    assert_eq!(
        state.handle_request(IndexRequest::SetRoots {
            roots: roots.iter().map(|root| (*root).to_owned()).collect(),
        }),
        IndexResponse::Ack
    );
}

#[cfg(windows)]
#[test]
fn incremental_service_preserves_other_volume() {
    let state = incremental_service_fixture();
    let (entered, resume) = gate(&state);
    set_service_roots(&state, &[r"R:\", r"S:\work"]);
    entered.recv_timeout(Duration::from_secs(8)).unwrap();
    assert_eq!(state.status_snapshot().file_count, 2);
    assert_eq!(
        state
            .execute_query("beta.txt", FileCategory::Document, 10, vec![])
            .0
            .len(),
        1
    );
    resume.send(()).unwrap();
    wait_until("partial rebuild", || !state.status_snapshot().is_scanning);
    assert!(state.volumes.read().usn_volumes.contains_key(r"S:\"));
    assert_eq!(
        state
            .execute_query("beta.txt", FileCategory::Document, 10, vec![])
            .0
            .len(),
        1
    );
    state.stop_all();
}

#[cfg(windows)]
#[test]
fn incremental_service_root_filter_without_mft_rebuild() {
    let state = incremental_service_fixture();
    set_service_roots(&state, &[r"R:\documents\sub", r"S:\work"]);
    assert_eq!(state.status_snapshot().file_count, 1);
    assert!(!state.status_snapshot().is_scanning);
    assert!(
        state
            .execute_query("alpha.txt", FileCategory::Document, 10, vec![])
            .0
            .is_empty()
    );
    assert_eq!(state.rebuild_count.load(Ordering::Acquire), 0);
    state.stop_all();
}

#[cfg(windows)]
#[test]
fn incremental_service_unknown_size_stays_excluded() {
    let state = incremental_service_fixture();
    state.handle_request(IndexRequest::SetPaused { paused: true });
    set_service_roots(&state, &[r"R:\", r"S:\work"]);
    assert_eq!(state.status_snapshot().file_count, 2);
    let mut limits = config();
    limits.max_file_size_bytes = Some(1);
    state.apply_exclusions(limits);
    assert_eq!(state.status_snapshot().file_count, 0);
    assert!(state.usn_store.read().is_empty());
    state.stop_all();
}

#[test]
fn size_limit_invalidates_unknown_usn_lengths_and_resumes_with_metadata() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("small.txt"), b"a").unwrap();
    std::fs::write(tmp.path().join("large.txt"), b"abc").unwrap();
    let state = Arc::new(IndexdState::new().unwrap());
    let roots = vec![tmp.path().to_owned()];
    *state.roots.write() = roots.clone();
    state
        .volumes
        .write()
        .usn_volumes
        .insert("mock".into(), roots);
    state.usn_store.write().insert_file(
        nianova_index::NO_PARENT,
        "unknown.txt",
        "txt",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
    state.store_usn_counts(1, 0);
    state.handle_request(IndexRequest::SetPaused { paused: true });
    let mut cfg = config();
    cfg.max_file_size_bytes = Some(1);
    assert!(matches!(
        state.apply_exclusions(cfg),
        IndexResponse::ExclusionsApplied(_)
    ));
    assert_eq!(state.status_snapshot().file_count, 0);
    assert!(state.pending_rebuild.load(Ordering::Acquire));
    assert!(state.usn_store.read().is_empty());
    state.handle_request(IndexRequest::SetPaused { paused: false });
    wait_until("fallback metadata", || {
        let status = state.status_snapshot();
        !status.is_scanning && !status.volumes.is_empty()
    });
    // The randomly generated root name can itself fuzzy-match "txt".
    let (hits, _) = state.execute_query("txt", FileCategory::Document, 10, vec![]);
    assert_eq!(hits.len(), 1, "root={:?}, hits={hits:?}", tmp.path());
    assert_eq!(hits[0].item.title, "small.txt");
    assert_eq!(hits[0].item.file_entry.as_ref().unwrap().size_bytes, 1);
    #[cfg(windows)]
    assert!(
        matches!(&state.status_snapshot().volumes[0], VolumeBackendStatusDto::DirFallback { reason, .. } if reason.contains("size limit"))
    );
    state.stop_all();
}

#[test]
fn moving_an_untracked_tree_into_scope_refreshes_only_that_volume() {
    use nianova_platform::UsnVolumeEntry;
    let state = Arc::new(IndexdState::new().unwrap());
    let generation = state.rebuild_gen.load(Ordering::Acquire);
    let volume = r"D:\";
    let dir = UsnVolumeEntry {
        frn: 10,
        parent_frn: 5,
        name: "root".into(),
        is_dir: true,
        is_hidden: false,
        is_system: false,
    };
    let snapshot = UsnSnapshot {
        volume_root: volume.into(),
        cursor: UsnJournalCursor {
            journal_id: 1,
            next_usn: 9,
        },
        entries: vec![
            dir.clone(),
            UsnVolumeEntry {
                frn: 20,
                name: "outside".into(),
                ..dir.clone()
            },
            UsnVolumeEntry {
                frn: 21,
                parent_frn: 20,
                name: "nested.txt".into(),
                is_dir: false,
                ..dir
            },
        ],
    };
    let mut index = UsnVolumeIndex::from_snapshot(
        snapshot,
        &[PathBuf::from(r"D:\root")],
        &state.exclusion.read().1,
        &mut state.usn_store.write(),
    );
    assert!(!index.contains_frn(20));
    assert!(!index.contains_frn(21));

    // Test snapshot capture deliberately returns AccessDenied. Point its fallback
    // at a real temp directory to check that the missing child becomes searchable.
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir(tmp.path().join("inside")).unwrap();
    std::fs::write(tmp.path().join("inside/nested.txt"), b"moved").unwrap();
    {
        let mut layout = state.volumes.write();
        layout
            .usn_volumes
            .insert(volume.into(), vec![tmp.path().to_owned()]);
        layout.usn_volumes.insert(r"E:\".into(), Vec::new());
    }
    let events = [UsnRecordEvent::Rename {
        frn: 20,
        parent_frn: 10,
        name: "inside".into(),
        is_dir: true,
        is_hidden: false,
        is_system: false,
    }];
    {
        let _life = state.lifecycle_lock.lock();
        assert!(state.apply_usn_batch(&mut index, &events, generation));
    }
    wait_until("moved subtree refresh", || {
        !state.status_snapshot().is_scanning
            && !state
                .execute_query("nested.txt", FileCategory::All, 10, vec![])
                .0
                .is_empty()
    });
    assert!(state.volumes.read().usn_volumes.contains_key(r"E:\"));
    assert_eq!(state.rebuild_count.load(Ordering::Acquire), 0);
    state.stop_all();
}

#[test]
fn relaxing_usn_rules_while_paused_schedules_rebuild_on_resume() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("returned.txt"), b"a").unwrap();
    let state = Arc::new(IndexdState::new().unwrap());
    let roots = vec![tmp.path().to_owned()];
    *state.roots.write() = roots.clone();
    state
        .volumes
        .write()
        .usn_volumes
        .insert("mock".into(), roots);
    state.handle_request(IndexRequest::SetPaused { paused: true });
    let mut cfg = config();
    cfg.exclude_system = false;
    state.apply_exclusions(cfg);
    assert!(state.pending_rebuild.load(Ordering::Acquire));
    assert_eq!(state.active_rebuilds.load(Ordering::Acquire), 0);
    state.handle_request(IndexRequest::SetPaused { paused: false });
    wait_until("relaxed rules", || {
        !state.status_snapshot().is_scanning && state.status_snapshot().file_count > 0
    });
    assert_eq!(
        state
            .execute_query("returned", FileCategory::All, 10, vec![])
            .0
            .len(),
        1
    );
    state.stop_all();
}

#[test]
fn changing_rules_during_rebuild_supersedes_the_old_generation() {
    let tmp = TempDir::new().unwrap();
    let state = Arc::new(IndexdState::new().unwrap());
    let (entered, resume) = gate(&state);
    state.handle_request(IndexRequest::SetRoots {
        roots: vec![tmp.path().to_string_lossy().into_owned()],
    });
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let generation = state.rebuild_gen.load(Ordering::Acquire);
    let cancelled = state.capture_cancel.lock().clone();
    let mut next = config();
    next.exclude_hidden = true;
    state.apply_exclusions(next);
    assert!(!state.rebuild_is_current(generation));
    assert!(cancelled.load(Ordering::Acquire));
    resume.send(()).unwrap();
    wait_until("replacement rebuild", || {
        !state.status_snapshot().is_scanning
    });
    assert_eq!(state.rebuild_count.load(Ordering::Acquire), 2);
    assert_eq!(state.status_snapshot().volumes.len(), 1);
    state.stop_all();
}

#[test]
fn superseded_usn_query_does_not_return_stale_hits() {
    let state = Arc::new(IndexdState::new().unwrap());
    state
        .volumes
        .write()
        .usn_volumes
        .insert("mock".into(), Vec::new());
    let mut store = state.usn_store.write();
    store.insert_file(
        nianova_index::NO_PARENT,
        "old.txt",
        "txt",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
    let reader = Arc::clone(&state);
    let query =
        std::thread::spawn(move || reader.execute_query("old", FileCategory::All, 10, vec![]));
    wait_until("query started", || {
        state.query_gen.load(Ordering::Acquire) > 0
    });
    {
        let _life = state.lifecycle_lock.lock();
        state.cancel_queries();
    }
    drop(store);
    let (hits, counts) = query.join().unwrap();
    assert!(hits.is_empty());
    assert_eq!(counts.all, 0);
    assert_eq!(
        state
            .execute_query("old", FileCategory::All, 10, vec![])
            .0
            .len(),
        1
    );
    state.stop_all();
}

#[test]
fn browse_remote_and_local_return_same_order() {
    use nianova_index::browse::BrowseRequest;
    use nianova_index::client::RankedQuery;
    use nianova_index::ranking::RankingContext;
    let tmp = TempDir::new().unwrap();
    for name in ["alpha.txt", "alphabet.txt", "beta.txt"] {
        std::fs::write(tmp.path().join(name), b"fixture").unwrap();
    }
    let roots = vec![tmp.path().to_owned()];
    let (name, server) = fixture();
    let remote = HybridIndexEngine::with_intervals(
        config(),
        Some(name),
        Duration::from_millis(10),
        Duration::from_millis(20),
        Duration::from_millis(200),
    )
    .unwrap();
    let local = HybridIndexEngine::new(config(), None).unwrap();
    remote.apply_roots(roots.clone());
    local.apply_roots(roots);
    wait_until("both query views", || {
        local.stats().file_count == 3
            && remote.stats().mode == nianova_index::IndexMode::ServiceConnected
            && remote.stats().file_count == 3
    });
    for engine in [&local, &remote] {
        let req = BrowseRequest {
            category: FileCategory::All,
            page_size: 2,
            cursor: None,
        };
        let first = engine.browse(&req, engine.next_query_gen()).unwrap();
        let next = engine
            .browse(
                &BrowseRequest {
                    cursor: first.next_cursor,
                    ..req
                },
                engine.next_query_gen(),
            )
            .unwrap();
        assert_eq!(next.items.len(), 1);
        let names: HashSet<_> = first
            .items
            .into_iter()
            .chain(next.items)
            .map(|item| item.title)
            .collect();
        assert_eq!(
            names,
            ["alpha.txt", "alphabet.txt", "beta.txt"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
        let query = RankedQuery {
            query: "alpha.txt".to_owned(),
            category: FileCategory::All,
            limit: 10,
            context: Arc::new(RankingContext::default()),
        };
        assert_eq!(
            engine
                .search_ranked(&query, engine.next_query_gen())
                .unwrap()
                .0[0]
                .title,
            "alpha.txt"
        );
    }
    drop(server);
}

#[test]
fn ranked_ipc_pages_merge_sources_without_duplicates() {
    use nianova_index::ranked_page::*;
    let tmp = TempDir::new().unwrap();
    for i in 0..1205 {
        std::fs::write(tmp.path().join(format!("report-{i:04}.txt")), b"fixture").unwrap();
    }
    let roots = vec![tmp.path().to_owned()];
    let (name, server) = fixture();
    let remote = HybridIndexEngine::with_intervals(
        config(),
        Some(name),
        Duration::from_millis(10),
        Duration::from_millis(20),
        Duration::from_millis(500),
    )
    .unwrap();
    let local = HybridIndexEngine::new(config(), None).unwrap();
    remote.apply_roots(roots.clone());
    local.apply_roots(roots);
    wait_until("ranked page views", || {
        local.stats().file_count == 1205
            && remote.stats().mode == nianova_index::IndexMode::ServiceConnected
            && remote.stats().file_count == 1205
    });
    let launcher = nianova_index::LauncherApp::Shell {
        aumid: "Test.Package!App".into(),
        display_name: "report".into(),
        activity_ts: 0,
    };
    let overlapping = nianova_index::LauncherApp::from(nianova_ext_sdk::FileEntry {
        id: 1,
        name: "report-0000.txt".into(),
        path: tmp
            .path()
            .join("report-0000.txt")
            .to_string_lossy()
            .into_owned(),
        parent_dir: tmp.path().to_string_lossy().into_owned(),
        extension: "txt".into(),
        category: FileCategory::App,
        size_bytes: 7,
        modified_ts: 0,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    });
    for engine in [&local, &remote] {
        engine.set_launcher_apps(vec![launcher.clone(), overlapping.clone()]);
    }
    use nianova_index::ranking::{RankingContext, UsageStats};
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let frequent = nianova_index::LauncherApp::shell_key("Test.Package!App");
    let context = Arc::new(RankingContext {
        now_ms,
        usage: [(
            frequent.clone(),
            UsageStats {
                open_count: 20,
                last_opened_at_ms: Some(now_ms),
            },
        )]
        .into(),
    });
    for query in ["report", ""] {
        let pages = [&local, &remote].map(|engine| {
            let mut request = RankedPageRequest {
                query: query.to_owned(),
                category: FileCategory::All,
                page_size: 100,
                context: context.clone(),
                session_id: 1,
                cursor: None,
            };
            let mut found = Vec::new();
            loop {
                let page = engine
                    .search_ranked_page(&request, engine.next_query_gen())
                    .unwrap();
                // The All filter counts folders, while its default list shows launchers and files.
                assert_eq!(page.counts.all - page.counts.folder, 1206);
                found.extend(page.items.into_iter().map(|item| result_key(&item)));
                request.cursor = page.next_cursor;
                if request.cursor.is_none() {
                    break;
                }
                assert!(found.len() <= 1206);
            }
            assert_eq!(found.len(), 1206);
            assert_eq!(found.iter().collect::<HashSet<_>>().len(), 1206);
            if query.is_empty() {
                assert_eq!(found.first(), Some(&frequent));
                let quick = engine
                    .search_ranked_page(
                        &RankedPageRequest {
                            page_size: 50,
                            cursor: None,
                            ..request
                        },
                        engine.next_query_gen(),
                    )
                    .unwrap();
                assert!(
                    quick
                        .items
                        .iter()
                        .map(result_key)
                        .eq(found[..50].iter().cloned())
                );
            }
            found
        });
        assert_eq!(pages[0], pages[1]);
    }
    drop(server);
}

#[test]
fn ranked_ipc_rejects_old_revision_and_invalid_page() {
    let state = Arc::new(IndexdState::new().unwrap());
    let request = IndexRequest::RankedPage {
        request_id: 7,
        session_id: 4,
        query: "foo".into(),
        category: FileCategory::All,
        page_size: 101,
        cursor: None,
        context: nianova_ipc::protocol::SearchContextDto {
            now_ms: 0,
            usage: vec![],
            app_paths: vec![],
        },
    };
    assert!(
        matches!(state.handle_request(request), IndexResponse::Error { code, .. } if code == "invalid_ranked_page")
    );
}
