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
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].0.as_deref(), Some("D:\\"));
    assert_eq!(groups[0].1.len(), 2);
    assert_eq!(groups[1].0.as_deref(), Some("C:\\"));
    assert_eq!(groups[2].0, None);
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
        placement: None,
        secondary_actions: Vec::new(),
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

fn set_paused(state: &Arc<IndexdState>, paused: bool) {
    let _ = state.handle_request(IndexRequest::SetPaused { paused });
}

fn set_mock_usn_roots(state: &IndexdState, roots: Vec<PathBuf>) {
    state
        .volumes
        .write()
        .usn_volumes
        .insert("mock".into(), roots);
}

fn insert_usn_doc(store: &mut nianova_index::IndexStore, parent: u32, name: &str) {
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
}

fn remote_engine(pipe_name: String, scan_interval_ms: u64) -> HybridIndexEngine {
    HybridIndexEngine::with_intervals(
        config(),
        Some(pipe_name),
        Duration::from_millis(10),
        Duration::from_millis(20),
        Duration::from_millis(scan_interval_ms),
    )
    .unwrap()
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
fn idle_client_beyond_io_timeout_stays_connected_and_stop_is_prompt() {
    let (name, mut server) = fixture();
    // Non-elevated indexd may use a recycled single pipe instance, so hold one client open.
    let mut client = connect(&name);
    assert!(matches!(
        request(&mut client, IndexRequest::Ping),
        IndexResponse::Pong { .. }
    ));

    // Stay idle longer than the 5s read slice (CLIENT_IO_TIMEOUT) but well below CLIENT_IDLE_TIMEOUT.
    std::thread::sleep(Duration::from_millis(6200));
    assert!(
        matches!(
            request(&mut client, IndexRequest::Ping),
            IndexResponse::Pong { .. }
        ),
        "connection must survive idle longer than CLIENT_IO_TIMEOUT"
    );

    // Keep the client connected while stopping: stop() must not wait on the client's idle read slice.
    let started = Instant::now();
    server.stop();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(6),
        "stop() took too long with an idle client connected: {elapsed:?}"
    );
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

#[test]
fn query_with_usize_max_limit_is_clamped_safely() {
    let (name, server) = fixture();
    let state = &server.server.state;
    set_mock_usn_roots(state, Vec::new());
    {
        let mut store = state.usn_store.write();
        for i in 0..=MAX_QUERY_LIMIT {
            insert_usn_doc(
                &mut store,
                nianova_index::NO_PARENT,
                &format!("notes{i}.txt"),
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
        insert_usn_doc(&mut store, parent, name);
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

fn set_service_roots(state: &Arc<IndexdState>, roots: &[&str]) {
    assert_eq!(
        state.handle_request(IndexRequest::SetRoots {
            roots: roots.iter().map(|root| (*root).to_owned()).collect(),
        }),
        IndexResponse::Ack
    );
}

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

#[test]
fn incremental_service_unknown_size_stays_excluded() {
    let state = incremental_service_fixture();
    set_paused(&state, true);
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
    set_mock_usn_roots(&state, roots);
    insert_usn_doc(
        &mut state.usn_store.write(),
        nianova_index::NO_PARENT,
        "unknown.txt",
    );
    state.store_usn_counts(1, 0);
    set_paused(&state, true);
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
    let snapshot = UsnSnapshot::from_entries(
        volume.into(),
        UsnJournalCursor {
            journal_id: 1,
            next_usn: 9,
        },
        vec![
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
    );
    let index = UsnVolumeIndex::from_snapshot(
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
        let index = Mutex::new(index);
        assert!(state.apply_usn_batch(&index, &events, generation));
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
    set_mock_usn_roots(&state, roots);
    set_paused(&state, true);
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
    set_mock_usn_roots(&state, Vec::new());
    let mut store = state.usn_store.write();
    insert_usn_doc(&mut store, nianova_index::NO_PARENT, "old.txt");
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
    let remote = remote_engine(name, 200);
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
    let remote = remote_engine(name, 500);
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
        install_dir: None,
        target_path: None,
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
        },
    };
    assert!(
        matches!(state.handle_request(request), IndexResponse::Error { code, .. } if code == "invalid_ranked_page")
    );
}

#[test]
fn m1b_off_lock_rebuild_concurrent_queries_no_deadlock_and_volume_isolation() {
    let state = incremental_service_fixture();

    // Readers hammer GetStatus/execute_query while main thread drives full and USN rebuilds.
    let readers: Vec<_> = (0..3)
        .map(|i| {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                for round in 0..80 {
                    let status = state.status_snapshot();
                    assert!(status.file_count <= 100_000);
                    let query = if i % 2 == 0 { "alpha.txt" } else { "beta.txt" };
                    let _ = state.execute_query(query, FileCategory::Document, 20, vec![]);
                    if round % 10 == 0 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        })
        .collect();

    let gen_num = state.rebuild_gen.load(Ordering::Acquire);
    state.run_usn_volume_rebuild(vec![r"R:\".to_owned()], gen_num);
    for r in readers {
        r.join().unwrap();
    }
    state.stop_all();

    // Reset fixture state so partial rebuild of R: tests volume isolation against S:.
    let state2 = incremental_service_fixture();
    *state2.pending_groups.lock() = Some(HashSet::from([Some(r"R:\".to_owned())]));
    let gen2 = state2.rebuild_gen.load(Ordering::Acquire);
    let state2_bg = Arc::clone(&state2);
    let (reader_tx, reader_rx) = mpsc::channel();
    let r2 = std::thread::spawn(move || {
        for _ in 0..50 {
            let _ = state2_bg.status_snapshot();
            let _ = state2_bg.execute_query("beta.txt", FileCategory::Document, 10, vec![]);
        }
        let _ = reader_tx.send(());
    });
    state2.run_full_rebuild(gen2);
    r2.join().unwrap();
    reader_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // S: volume entry must not be removed by R:-only partial rebuild; R: became fallback.
    let (_, beta_hits) = state2.execute_query("beta.txt", FileCategory::Document, 10, vec![]);
    assert_eq!(beta_hits.all, 1, "R:-only rebuild removed S: file beta.txt");
    let (_, alpha_hits) = state2.execute_query("alpha.txt", FileCategory::Document, 10, vec![]);
    assert_eq!(alpha_hits.all, 0, "R: stale alpha.txt survived R: rebuild");
    {
        let layout = state2.volumes.read();
        assert!(layout.usn_volumes.contains_key(r"S:\"));
        assert!(!layout.usn_volumes.contains_key(r"R:\"));
    }
    state2.stop_all();
}

#[test]
fn m1b_ipc_server_rebuilds_with_concurrent_queries_pause_and_exclusions() {
    let (name, _server) = fixture();
    let state = Arc::clone(&_server.server.state);
    let tmp_a = TempDir::new().unwrap();
    let tmp_b = TempDir::new().unwrap();
    std::fs::write(tmp_a.path().join("alpha_doc.txt"), b"a").unwrap();
    std::fs::write(tmp_b.path().join("beta_doc.txt"), b"b").unwrap();
    let roots = vec![
        tmp_a.path().to_string_lossy().into_owned(),
        tmp_b.path().to_string_lossy().into_owned(),
    ];

    let mut main_client = connect(&name);
    assert_eq!(
        request(&mut main_client, IndexRequest::SetRoots { roots }),
        IndexResponse::Ack
    );

    // In-process worker hammers direct handlers concurrently with the IPC client's requests
    // (single client connection over the pipe so restricted-SDDL single-instance pipes don't block accept).
    let stop_worker = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_worker);
    let worker = std::thread::spawn(move || {
        while !worker_stop.load(Ordering::Acquire) {
            assert!(matches!(
                state.handle_request(IndexRequest::GetStatus),
                IndexResponse::Status(_)
            ));
            let _ = state.execute_query("doc", FileCategory::All, 10, vec![]);
        }
    });

    for i in 0..40 {
        assert!(matches!(
            request(&mut main_client, IndexRequest::GetStatus),
            IndexResponse::Status(_)
        ));
        assert!(matches!(
            request(
                &mut main_client,
                IndexRequest::Query {
                    request_id: i as u64,
                    query: "doc".into(),
                    category: FileCategory::All,
                    limit: 10,
                    mru_boost: vec![],
                },
            ),
            IndexResponse::QueryResult { .. }
        ));
        if i % 5 == 0 {
            assert_eq!(
                request(
                    &mut main_client,
                    IndexRequest::SetPaused {
                        paused: i % 10 == 0,
                    },
                ),
                IndexResponse::Ack
            );
            assert!(matches!(
                request(&mut main_client, IndexRequest::TriggerRescan),
                IndexResponse::Ack
            ));
            let mut cfg = config();
            cfg.exclude_system = i % 2 == 0;
            assert!(matches!(
                request(
                    &mut main_client,
                    IndexRequest::SetExclusions {
                        config: exclusion_config_to_dto(&cfg),
                    }
                ),
                IndexResponse::ExclusionsApplied(_) | IndexResponse::Error { .. }
            ));
        }
    }
    assert_eq!(
        request(&mut main_client, IndexRequest::SetPaused { paused: false }),
        IndexResponse::Ack
    );
    stop_worker.store(true, Ordering::Release);
    worker.join().unwrap();

    assert!(matches!(
        request(&mut main_client, IndexRequest::Ping),
        IndexResponse::Pong { .. }
    ));
}

#[test]
fn m2_4_set_app_catalog_paths_validation_limits_and_atomicity() {
    use nianova_ipc::protocol::SearchContextDto;
    let state = Arc::new(IndexdState::new().unwrap());
    let valid_one = vec![r"D:\Apps\Tool.exe".to_owned()];
    assert_eq!(
        state.handle_request(IndexRequest::SetAppCatalogPaths {
            paths: valid_one.clone()
        }),
        IndexResponse::Ack
    );
    let gen_after_valid = state.view_gen.load(Ordering::Acquire);
    assert_eq!(state.app_catalog_paths.read().len(), 1);

    let over_50k: Vec<String> = (0..50_001)
        .map(|i| format!(r"D:\Apps\app_{i}.exe"))
        .collect();
    let exact_50k: Vec<String> = (0..50_000)
        .map(|i| format!(r"D:\Apps\app_{i}.exe"))
        .collect();

    let bad_cases = vec![
        over_50k,
        vec![r"D:\Apps\bad\0path.exe".replace("\\0", "\0")],
        vec!["x".repeat(32_769)],
        vec![String::new()],
    ];
    for bad in bad_cases {
        match state.handle_request(IndexRequest::SetAppCatalogPaths { paths: bad }) {
            IndexResponse::Error { code, .. } => {
                assert_eq!(code, "invalid_app_catalog_paths")
            }
            other => panic!("expected Error for invalid SetAppCatalogPaths, got {other:?}"),
        }
    }
    // Rejected requests must not mutate cached catalog or bump view_gen.
    assert_eq!(state.view_gen.load(Ordering::Acquire), gen_after_valid);
    assert_eq!(state.app_catalog_paths.read().len(), 1);

    assert_eq!(
        state.handle_request(IndexRequest::SetAppCatalogPaths {
            paths: vec!["a".repeat(32_768)]
        }),
        IndexResponse::Ack
    );
    assert_eq!(
        state.handle_request(IndexRequest::SetAppCatalogPaths { paths: exact_50k }),
        IndexResponse::Ack
    );
    assert_eq!(state.app_catalog_paths.read().len(), 50_000);
    let _ = SearchContextDto {
        now_ms: 0,
        usage: vec![],
    };
    state.stop_all();
}

#[test]
fn m2_4_set_app_catalog_paths_live_dedup_and_view_gen_cursor_invalidation() {
    use nianova_index::ranked_page::result_key;
    use nianova_ipc::protocol::{RankedPageCursorDto, SearchContextDto};

    let state = Arc::new(IndexdState::new().unwrap());
    let ctx = || SearchContextDto {
        now_ms: 1_800_000_000_000,
        usage: vec![],
    };
    {
        let mut store = state.usn_store.write();
        let dir = store.insert_dir(nianova_index::NO_PARENT, r"D:\Apps", false, false);
        let doc_dir = store.insert_dir(nianova_index::NO_PARENT, r"D:\Docs", false, false);
        store.insert_file(
            dir,
            "Tool.exe",
            "exe",
            FileCategory::App,
            0,
            1_700_000_000,
            false,
            false,
        );
        store.insert_file(
            dir,
            "Other.exe",
            "exe",
            FileCategory::App,
            0,
            1_700_000_000,
            false,
            false,
        );
        for name in ["SpecialDoc.txt", "SecondDoc.txt"] {
            store.insert_file(
                doc_dir,
                name,
                "txt",
                FileCategory::Document,
                0,
                1_700_000_000,
                false,
                false,
            );
        }
        state.store_usn_counts(store.file_count(), store.dir_count());
    }
    {
        let mut layout = state.volumes.write();
        layout
            .usn_volumes
            .insert("D:\\".to_owned(), vec![PathBuf::from(r"D:\")]);
        layout.statuses.push(VolumeBackendStatusDto::UsnMft {
            volume: "D:\\".to_owned(),
        });
    }

    let catalog = vec![
        normalize_match_key(r"D:\Apps\Tool.exe"),
        normalize_match_key(r"D:\Docs\SpecialDoc.txt"),
    ];

    // Before: both files visible.
    let r_before = state.handle_request(IndexRequest::RankedPage {
        request_id: 1,
        session_id: 9,
        query: String::new(),
        category: FileCategory::All,
        page_size: 1,
        cursor: None,
        context: ctx(),
    });
    let (rev_before, ranked_cursor_before, has_r_before_tool) = match &r_before {
        IndexResponse::RankedPage {
            hits,
            has_more,
            revision,
            ..
        } => {
            let has_tool = hits
                .iter()
                .any(|h| h.item.title.contains("Tool") || h.item.title.contains("SpecialDoc"));
            let last = hits.last().unwrap();
            let cursor = RankedPageCursorDto {
                query: String::new(),
                category: FileCategory::All,
                session_id: 9,
                revision: *revision,
                last_score: last.score,
                last_key: result_key(&last.item),
            };
            (revision, cursor, has_tool || *has_more)
        }
        other => panic!("unexpected RankedPage response: {other:?}"),
    };
    assert!(has_r_before_tool);

    let b_before = state.handle_request(IndexRequest::Browse {
        category: FileCategory::App,
        page_size: 1,
        cursor: None,
    });
    let browse_cursor_before = match &b_before {
        IndexResponse::BrowsePage { items, next, .. } => {
            assert_eq!(items.len(), 1, "expected two App items before dedup");
            next.clone()
        }
        other => panic!("unexpected Browse response: {other:?}"),
    };
    assert!(
        browse_cursor_before.is_some(),
        "Browse must produce next cursor before update"
    );

    // Valid cursor works before SetAppCatalogPaths.
    let same_cursor_browse = state.handle_request(IndexRequest::Browse {
        category: FileCategory::App,
        page_size: 1,
        cursor: browse_cursor_before.clone(),
    });
    assert!(
        matches!(same_cursor_browse, IndexResponse::BrowsePage { .. }),
        "cursor must be valid before update: {same_cursor_browse:?}"
    );

    let gen_before = state.view_gen.load(Ordering::Acquire);
    assert_eq!(
        state.handle_request(IndexRequest::SetAppCatalogPaths { paths: catalog }),
        IndexResponse::Ack
    );
    assert!(
        state.view_gen.load(Ordering::Acquire) > gen_before,
        "SetAppCatalogPaths must bump view_gen"
    );

    // Old cursors now rejected with cursor_invalid.
    match state.handle_request(IndexRequest::Browse {
        category: FileCategory::App,
        page_size: 1,
        cursor: browse_cursor_before,
    }) {
        IndexResponse::Error { code, .. } => assert_eq!(code, "cursor_invalid"),
        other => panic!("expected cursor_invalid for stale Browse cursor, got {other:?}"),
    }
    match state.handle_request(IndexRequest::RankedPage {
        request_id: 2,
        session_id: 9,
        query: String::new(),
        category: FileCategory::All,
        page_size: 1,
        cursor: Some(ranked_cursor_before),
        context: ctx(),
    }) {
        IndexResponse::Error { code, .. } => assert_eq!(code, "cursor_invalid"),
        other => panic!("expected cursor_invalid for stale RankedPage cursor, got {other:?}"),
    }
    let _ = rev_before;

    // New queries immediately dedup Tool.exe and SpecialDoc.txt.
    for q in ["", "Tool", "SpecialDoc"] {
        match state.handle_request(IndexRequest::RankedPage {
            request_id: 3,
            session_id: 9,
            query: q.to_owned(),
            category: FileCategory::All,
            page_size: 50,
            cursor: None,
            context: ctx(),
        }) {
            IndexResponse::RankedPage { hits, .. } => {
                for h in &hits {
                    let path = h
                        .item
                        .file_entry
                        .as_ref()
                        .map(|e| e.path.as_str())
                        .unwrap_or("");
                    assert!(
                        !path.ends_with("Tool.exe"),
                        "Tool.exe leaked into RankedPage({q})"
                    );
                    assert!(
                        !path.ends_with("SpecialDoc.txt"),
                        "SpecialDoc.txt leaked into RankedPage({q})"
                    );
                }
            }
            other => panic!("unexpected RankedPage({q}): {other:?}"),
        }
    }

    match state.handle_request(IndexRequest::Browse {
        category: FileCategory::App,
        page_size: 10,
        cursor: None,
    }) {
        IndexResponse::BrowsePage { items, .. } => {
            assert!(
                items.iter().all(|i| !i.title.contains("Tool.exe")),
                "Browse App did not dedup Tool.exe: {items:?}"
            );
            assert!(
                items.iter().any(|i| i.title.contains("Other.exe")),
                "Other.exe should remain in Browse App"
            );
        }
        other => panic!("unexpected Browse: {other:?}"),
    }

    // QuickRecommendations also honors cached app_catalog_paths for files.
    match state.handle_request(IndexRequest::QuickRecommendations {
        category: FileCategory::All,
        context: ctx(),
    }) {
        IndexResponse::Recommendations(rows) => {
            for r in &rows {
                let path = r
                    .item
                    .file_entry
                    .as_ref()
                    .map(|e| e.path.as_str())
                    .unwrap_or("");
                assert!(
                    !path.ends_with("SpecialDoc.txt"),
                    "SpecialDoc.txt leaked into QuickRecommendations"
                );
            }
        }
        other => panic!("unexpected Recommendations: {other:?}"),
    }
    state.stop_all();
}

fn dummy_usn_worker(wake_event: Arc<UsnWakeEvent>) -> UsnWorker {
    let matcher = ExclusionMatcher::compile(&config()).unwrap();
    let mut store = IndexStore::new();
    let usn_index = UsnVolumeIndex::from_snapshot(
        UsnSnapshot::from_entries(
            r"Q:\".into(),
            UsnJournalCursor {
                journal_id: 1,
                next_usn: 0,
            },
            Vec::new(),
        ),
        &[],
        &matcher,
        &mut store,
    );
    UsnWorker {
        stop_flag: Arc::new(AtomicBool::new(false)),
        wake_event,
        handle: None,
        usn_index: Arc::new(Mutex::new(usn_index)),
    }
}

#[test]
fn ping_and_get_status_do_not_reset_idle_or_wake_trimmed_workers() {
    let mut inner = IndexdState::new().unwrap();
    inner.started_at = Instant::now() - Duration::from_secs(60);
    let state = Arc::new(inner);
    let wake_event = Arc::new(UsnWakeEvent::new().unwrap());
    state
        .usn_workers
        .lock()
        .insert(r"Q:\".to_owned(), dummy_usn_worker(Arc::clone(&wake_event)));

    assert!(state.idle_duration() >= IDLE_TRIM_AFTER);
    assert!(state.maybe_trim_working_set_if_idle());
    assert!(state.idle_trimmed.load(Ordering::Acquire));
    assert!(
        !state.maybe_trim_working_set_if_idle(),
        "idle trim must only run once per idle period"
    );

    for req in [IndexRequest::Ping, IndexRequest::GetStatus] {
        state.handle_request(req);
        assert_eq!(state.last_activity_ms.load(Ordering::Acquire), 0);
        assert!(state.idle_trimmed.load(Ordering::Acquire));
        assert!(
            !wake_event.wait(Some(Duration::from_millis(30))),
            "Ping/GetStatus must not wake idle-trimmed USN workers"
        );
    }

    let resp = state.handle_request(IndexRequest::Query {
        request_id: 7,
        query: "report".into(),
        category: FileCategory::All,
        limit: 5,
        mru_boost: Vec::new(),
    });
    assert!(matches!(
        resp,
        IndexResponse::QueryResult { request_id: 7, .. }
    ));
    assert!(!state.idle_trimmed.load(Ordering::Acquire));
    assert!(state.last_activity_ms.load(Ordering::Acquire) >= 60_000);
    assert!(
        wake_event.wait(Some(Duration::from_secs(1))),
        "real activity leaving idle_trimmed must wake USN workers immediately"
    );
    state.stop_all();
}

#[test]
fn idle_trim_threshold_and_scanning_gate_are_enforced() {
    // Below IDLE_TRIM_AFTER must not trim even when no USN workers exist (fallback mode).
    let mut recent = IndexdState::new().unwrap();
    recent.started_at = Instant::now() - Duration::from_secs(10);
    assert!(recent.last_activity_ms.load(Ordering::Acquire) == 0);
    assert!(!recent.maybe_trim_working_set_if_idle());
    assert!(!recent.idle_trimmed.load(Ordering::Acquire));

    // Active rebuild suppresses idle trim even past IDLE_TRIM_AFTER.
    let mut scanning = IndexdState::new().unwrap();
    scanning.started_at = Instant::now() - Duration::from_secs(60);
    scanning.active_rebuilds.store(1, Ordering::Release);
    assert!(!scanning.maybe_trim_working_set_if_idle());
    assert!(!scanning.idle_trimmed.load(Ordering::Acquire));
}

#[test]
fn service_fallback_builds_v5_in_configured_cache() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("fallback");
    let cache = temp.path().join("index-mmap");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("fallback_cache_probe.txt"), b"probe").unwrap();
    let state = IndexdState::with_mmap_cache_dir(Some(cache.clone())).unwrap();
    assert_eq!(state.fallback_engine.mmap_dir(), Some(cache.clone()));
    state.fallback_engine.apply_roots(vec![root]);
    wait_until("fallback mmap scan", || {
        !state.fallback_engine.stats().is_scanning
    });
    assert!(state.fallback_engine.is_mmap_active());
    assert_eq!(state.fallback_engine.stats().file_count, 1);
    assert!(std::fs::read_dir(cache).unwrap().any(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "v5")
    }));
    state.stop_all();
}

#[test]
fn excluded_usn_noise_leaves_client_idle_and_allows_retrim_after_cooldown() {
    let mut inner = IndexdState::new().unwrap();
    inner.started_at = Instant::now() - Duration::from_secs(60);
    let state = Arc::new(inner);
    let worker = dummy_usn_worker(Arc::new(UsnWakeEvent::new().unwrap()));
    let generation = state.rebuild_gen.load(Ordering::Acquire);
    let events = [UsnRecordEvent::Delete { frn: 999 }];

    assert_eq!(IDLE_TRIM_AFTER, Duration::from_secs(15));
    assert_eq!(IDLE_RETRIM_INTERVAL, Duration::from_secs(20));
    assert!(!state.apply_usn_batch(&worker.usn_index, &events, generation));
    assert_eq!(state.last_activity_ms.load(Ordering::Acquire), 0);
    assert!(state.maybe_trim_working_set_if_idle());
    assert_eq!(state.next_idle_trim_delay(), None);

    assert!(!state.apply_usn_batch(&worker.usn_index, &events, generation));
    assert_eq!(state.last_activity_ms.load(Ordering::Acquire), 0);
    assert_eq!(state.status_snapshot().file_count, 0);
    assert!(!state.maybe_trim_working_set_if_idle());
    state.last_trim_ms.store(
        state.elapsed_ms() - IDLE_RETRIM_INTERVAL.as_millis() as u64,
        Ordering::Release,
    );
    assert!(state.maybe_trim_working_set_if_idle());
    assert_eq!(state.next_idle_trim_delay(), None);
    state.stop_all();
}

#[test]
fn unchanged_usn_basic_info_preserves_status_until_real_change() {
    let state = Arc::new(IndexdState::new().unwrap());
    let worker = dummy_usn_worker(Arc::new(UsnWakeEvent::new().unwrap()));
    worker
        .usn_index
        .lock()
        .update_roots(&[PathBuf::from(r"Q:\")]);
    let generation = state.rebuild_gen.load(Ordering::Acquire);
    let mut entry = nianova_platform::UsnVolumeEntry {
        frn: 12,
        parent_frn: 5,
        name: "status.txt".into(),
        is_dir: false,
        is_hidden: false,
        is_system: false,
    };
    assert!(!state.apply_usn_batch(
        &worker.usn_index,
        &[UsnRecordEvent::Create(entry.clone())],
        generation
    ));
    let before = state.status_snapshot();
    assert_eq!(before.file_count, 1);
    state.usn_last_updated_ts.store(42, Ordering::Release);
    assert!(!state.apply_usn_batch(
        &worker.usn_index,
        &[UsnRecordEvent::BasicInfoChange(entry.clone())],
        generation
    ));
    let unchanged = state.status_snapshot();
    assert_eq!(unchanged.file_count, before.file_count);
    assert_eq!(unchanged.dir_count, before.dir_count);
    assert_eq!(state.usn_last_updated_ts.load(Ordering::Acquire), 42);

    entry.name = "changed.txt".into();
    assert!(!state.apply_usn_batch(
        &worker.usn_index,
        &[UsnRecordEvent::BasicInfoChange(entry)],
        generation
    ));
    assert!(state.usn_last_updated_ts.load(Ordering::Acquire) > 42);
    assert_eq!(state.status_snapshot().file_count, 1);
    state.stop_all();
}

#[test]
fn stop_signals_the_active_usn_coalesce_wait() {
    let state = IndexdState::new().unwrap();
    let event = Arc::new(UsnWakeEvent::new().unwrap());
    let mut worker = dummy_usn_worker(Arc::clone(&event));
    let stopped = Arc::clone(&worker.stop_flag);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    worker.handle = Some(std::thread::spawn(move || {
        entered_tx.send(()).unwrap();
        let signaled = event.wait(Some(ACTIVE_USN_COALESCE));
        result_tx
            .send((signaled, stopped.load(Ordering::Acquire)))
            .unwrap();
    }));
    state.usn_workers.lock().insert(r"Q:\".into(), worker);
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    state.stop_all();
    assert_eq!(
        result_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        (true, true)
    );
}

#[test]
fn usn_delete_compaction_remaps_other_volume_for_queries_and_later_deletes() {
    use nianova_platform::UsnVolumeEntry;

    let state = Arc::new(IndexdState::new().unwrap());
    let generation = state.rebuild_gen.load(Ordering::Acquire);
    let mut indexes = Vec::new();
    for (volume, count, name) in [(r"R:\", 1100, "first"), (r"S:\", 1, "second")] {
        let dir = UsnVolumeEntry {
            frn: 10,
            parent_frn: 5,
            name: "work".into(),
            is_dir: true,
            is_hidden: false,
            is_system: false,
        };
        let mut entries = vec![dir.clone()];
        entries.extend((0..count).map(|i| UsnVolumeEntry {
            frn: 20 + i,
            parent_frn: 10,
            name: format!("{name}_{i:04}.txt"),
            is_dir: false,
            ..dir.clone()
        }));
        let roots = vec![PathBuf::from(volume).join("work")];
        let mut store = state.usn_store.write();
        let index = UsnVolumeIndex::from_snapshot(
            UsnSnapshot::from_entries(
                volume.into(),
                UsnJournalCursor {
                    journal_id: 1,
                    next_usn: 9,
                },
                entries,
            ),
            &roots,
            &state.exclusion.read().1,
            &mut store,
        );
        state.store_usn_counts(store.file_count(), store.dir_count());
        let index = Arc::new(Mutex::new(index));
        state.usn_workers.lock().insert(
            volume.into(),
            UsnWorker {
                usn_index: Arc::clone(&index),
                ..dummy_usn_worker(Arc::new(UsnWakeEvent::new().unwrap()))
            },
        );
        state
            .volumes
            .write()
            .usn_volumes
            .insert(volume.into(), roots);
        indexes.push(index);
    }
    assert_eq!(state.status_snapshot().file_count, 1101);
    assert!(state.usn_store.read().is_file_alive(1100));
    let deletes = (20..1020)
        .map(|frn| UsnRecordEvent::Delete { frn })
        .collect::<Vec<_>>();
    assert!(!state.apply_usn_batch(&indexes[0], &deletes, generation));
    assert_eq!(state.status_snapshot().file_count, 101);
    assert!(
        !state.usn_store.read().is_file_alive(1100),
        "expected compaction to move the second volume's file"
    );
    assert_eq!(
        state
            .execute_query("second_0000", FileCategory::All, 10, vec![])
            .0
            .len(),
        1
    );
    assert!(!state.apply_usn_batch(
        &indexes[1],
        &[UsnRecordEvent::Delete { frn: 20 }],
        generation
    ));
    assert_eq!(state.status_snapshot().file_count, 100);
    assert!(
        state
            .execute_query("second_0000", FileCategory::All, 10, vec![])
            .0
            .is_empty()
    );
    assert_eq!(
        state
            .execute_query("first_1000", FileCategory::All, 10, vec![])
            .0
            .len(),
        1
    );
    state.stop_all();
}

#[test]
fn partial_frame_client_stalls_past_io_timeout_and_is_disconnected() {
    use std::io::Write;

    let (name, _server) = fixture();
    let mut partial = connect(&name);
    partial
        .set_io_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    partial.write_all(b"NVIX").unwrap();
    partial.flush().unwrap();

    let started = Instant::now();
    let read_res = std::io::Read::read(&mut partial, &mut [0u8; 16]);
    let elapsed = started.elapsed();
    assert!(
        matches!(read_res, Ok(0) | Err(_)),
        "server must close a stalled mid-header stream, got {read_res:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(4_500) && elapsed < Duration::from_secs(10),
        "disconnect should come from server CLIENT_IO_TIMEOUT (~5s), got {elapsed:?}"
    );
    drop(partial);

    let mut healthy = connect(&name);
    assert!(matches!(
        request(&mut healthy, IndexRequest::Ping),
        IndexResponse::Pong { .. }
    ));
    assert!(matches!(
        request(&mut healthy, IndexRequest::GetStatus),
        IndexResponse::Status(_)
    ));
}

#[test]
fn phase_c_describe_usn_unavailable_chinese_and_size_limit_compat() {
    for (reason, expected) in [
        (
            UsnUnavailableReason::AccessDenied,
            "权限不足：访问 NTFS 卷被拒绝（需管理员权限）",
        ),
        (
            UsnUnavailableReason::NotNtfs,
            "非 NTFS 文件系统，不支持 USN 日志",
        ),
        (
            UsnUnavailableReason::JournalInactive,
            "NTFS USN 日志未激活或已被重置",
        ),
        (
            UsnUnavailableReason::JournalNotActive,
            "NTFS 变更日志未启用且无法自动创建",
        ),
        (
            UsnUnavailableReason::JournalEntryDeleted,
            "NTFS USN 日志游标已过期或被环回覆盖",
        ),
        (
            UsnUnavailableReason::JournalDeleting,
            "NTFS USN 日志正在删除中，暂时不可用",
        ),
        (
            UsnUnavailableReason::UnsupportedPlatform,
            "当前平台不支持 NTFS USN 日志",
        ),
    ] {
        assert_eq!(describe_usn_unavailable(&reason), expected);
    }

    // Backwards compatibility with existing callers passing raw "size limit" messages.
    let size_msg = "USN journal size limit reached (size limit exceeded)";
    assert_eq!(
        describe_usn_unavailable(&UsnUnavailableReason::Io(size_msg.to_owned())),
        size_msg,
        "size limit messages must pass through verbatim"
    );

    let ntfs_msg = "NTFS USN custom device error";
    assert_eq!(
        describe_usn_unavailable(&UsnUnavailableReason::Io(ntfs_msg.to_owned())),
        ntfs_msg
    );
    assert_eq!(
        describe_usn_unavailable(&UsnUnavailableReason::Io("cancelled".into())),
        "USN 枚举已取消"
    );
    assert_eq!(
        describe_usn_unavailable(&UsnUnavailableReason::Io("disk glitch".into())),
        "NTFS USN 读取失败（disk glitch）"
    );
}

#[test]
fn phase_c_usn_recoverability_predicate_and_attempt_counter_lifecycle() {
    // The retry predicate used by the USN worker loop: only JournalEntryDeleted and
    // JournalInactive enter the self-heal retry path; other errors fall back immediately.
    let retryable = |r: &UsnUnavailableReason| {
        r.is_journal_recoverable() || matches!(r, UsnUnavailableReason::JournalInactive)
    };
    assert!(retryable(&UsnUnavailableReason::JournalEntryDeleted));
    assert!(retryable(&UsnUnavailableReason::JournalInactive));
    for non_retry in [
        UsnUnavailableReason::JournalNotActive,
        UsnUnavailableReason::JournalDeleting,
        UsnUnavailableReason::AccessDenied,
        UsnUnavailableReason::NotNtfs,
        UsnUnavailableReason::UnsupportedPlatform,
        UsnUnavailableReason::Io("io error".into()),
    ] {
        assert!(
            !retryable(&non_retry),
            "{non_retry:?} must not self-heal retry"
        );
    }

    // usn_recovery_attempts bookkeeping on IndexdState: initial state and
    // cleanup on fallback transition (per-volume isolation).
    let state = IndexdState::new().unwrap();
    assert!(state.usn_recovery_attempts.lock().is_empty());

    let vol_d = r"D:\";
    let vol_e = r"E:\";
    state
        .usn_recovery_attempts
        .lock()
        .insert(vol_d.to_owned(), 3u8);
    state
        .usn_recovery_attempts
        .lock()
        .insert(vol_e.to_owned(), 2u8);
    {
        let mut layout = state.volumes.write();
        layout
            .usn_volumes
            .insert(vol_d.to_owned(), vec![PathBuf::from(r"D:\Docs")]);
        layout.statuses.push(VolumeBackendStatusDto::UsnMft {
            volume: vol_d.to_owned(),
        });
    }

    let reason = "USN 连续原地自愈失败已达 3 次".to_owned();
    state.move_to_fallback(vol_d, &[PathBuf::from(r"D:\Docs")], reason.clone());

    assert!(
        !state.usn_recovery_attempts.lock().contains_key(vol_d),
        "move_to_fallback clears recovery attempts for degraded volume"
    );
    assert_eq!(
        state.usn_recovery_attempts.lock().get(vol_e).copied(),
        Some(2),
        "other volumes' recovery attempts are untouched"
    );
    assert!(!state.volumes.read().usn_volumes.contains_key(vol_d));
    assert!(state.volumes.read().statuses.iter().any(|s| matches!(
        s,
        VolumeBackendStatusDto::DirFallback { volume, reason: r } if volume == vol_d && r == &reason
    )));
}

#[test]
fn phase_c_decide_usn_recovery_step_transitions() {
    assert_eq!(
        decide_usn_recovery_step(1),
        UsnRecoveryStep::RetryInPlace {
            attempt: 1,
            backoff: Duration::from_millis(200),
        }
    );
    assert_eq!(
        decide_usn_recovery_step(2),
        UsnRecoveryStep::RetryInPlace {
            attempt: 2,
            backoff: Duration::from_millis(500),
        }
    );
    assert_eq!(
        decide_usn_recovery_step(3),
        UsnRecoveryStep::RetryInPlace {
            attempt: 3,
            backoff: Duration::from_millis(1000),
        }
    );
    assert_eq!(
        decide_usn_recovery_step(4),
        UsnRecoveryStep::FallbackAfterExhaustedRetries
    );
    // Beyond 3 retries stays in fallback (never loops back into retry).
    assert_eq!(
        decide_usn_recovery_step(5),
        UsnRecoveryStep::FallbackAfterExhaustedRetries
    );
}
