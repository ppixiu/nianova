//! Tests for OcrManager status registry, model lifecycle guards, and subscriptions.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use nianova_ext_sdk::{
    HostOcr, NianovaError, OcrEngineStatus, OcrImage, OcrLanguageInfo, OcrRequest, OcrResult,
    OcrStatusSubscription,
};
use nianova_ocr::{
    ArtifactSpec, ModelSpec, OcrManager, OcrStorageDirs, REQUIRED_MODEL_FILES, RUNTIME_SPEC,
    RuntimeSpec, builtin_model_specs, find_model_spec, is_runtime_ready, ort_runtime_initialized,
    runtime_install_dir,
};
use nianova_platform::SystemOcrBackend;
use sha2::{Digest, Sha256};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

/// Minimal self-cleaning temporary directory helper (avoids extra dev-dependencies).
struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nianova-ocr-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp root");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn dirs(&self) -> OcrStorageDirs {
        OcrStorageDirs {
            models_dir: self.0.join("models"),
            runtime_dir: self.0.join("runtime"),
            temp_dir: self.0.join("tmp"),
        }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct MockSystemOcr {
    languages: Vec<OcrLanguageInfo>,
    calls: Mutex<Vec<(u32, u32, Option<String>)>>,
}

impl MockSystemOcr {
    fn with_languages(tags: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            languages: tags
                .iter()
                .map(|tag| OcrLanguageInfo {
                    tag: (*tag).to_owned(),
                    display_name: format!("Lang {tag}"),
                })
                .collect(),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl SystemOcrBackend for MockSystemOcr {
    fn available_languages(&self) -> Vec<OcrLanguageInfo> {
        self.languages.clone()
    }

    fn recognize(
        &self,
        image: &OcrImage,
        language: Option<&str>,
    ) -> nianova_ext_sdk::Result<OcrResult> {
        self.calls
            .lock()
            .unwrap()
            .push((image.width, image.height, language.map(str::to_owned)));
        Ok(OcrResult {
            engine_id: "system".into(),
            language: language.map(str::to_owned),
            text: format!("sys-{}x{}", image.width, image.height),
            lines: Vec::new(),
            elapsed_ms: 2,
        })
    }
}

fn request(engine_id: Option<&str>) -> OcrRequest {
    OcrRequest {
        image: OcrImage::new(8, 6, vec![255u8; 8 * 6 * 4]).unwrap(),
        engine_id: engine_id.map(str::to_owned),
        language: Some("auto".into()),
    }
}

/// Writes `manifest.json` and `model.bin` only — no required PP-OCR model layout.
fn install_manifest_only_model(dirs: &OcrStorageDirs, id: &str) -> u64 {
    let dir = dirs.models_dir.join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), b"{\"version\":1}").unwrap();
    fs::write(dir.join("model.bin"), vec![7u8; 1024]).unwrap();
    fs::metadata(dir.join("manifest.json")).unwrap().len() + 1024
}

/// Writes `manifest.json` and all four required model files; returns total on-disk bytes.
fn install_complete_model(dirs: &OcrStorageDirs, spec: &ModelSpec) -> u64 {
    let dir = dirs.models_dir.join(spec.id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), b"{\"version\":1}").unwrap();
    for rel in spec.required_paths() {
        let content = format!("payload-of-{rel}-for-{}", spec.id);
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content.as_bytes()).unwrap();
    }
    let mut total = fs::metadata(dir.join("manifest.json")).unwrap().len();
    for rel in spec.required_paths() {
        total += fs::metadata(dir.join(rel)).unwrap().len();
    }
    total
}

/// Writes `onnxruntime.dll` and `runtime-manifest.json` so `is_runtime_ready` returns true.
fn install_fake_runtime(dirs: &OcrStorageDirs) {
    let dir = runtime_install_dir(&dirs.runtime_dir, &RUNTIME_SPEC);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("onnxruntime.dll"), vec![0x5Au8; 2048]).unwrap();
    fs::write(
        dir.join("runtime-manifest.json"),
        format!("{{\"version\":\"{}\"}}", RUNTIME_SPEC.version),
    )
    .unwrap();
}

fn engine_by_id<'a>(
    engines: &'a [nianova_ext_sdk::OcrEngineInfo],
    id: &str,
) -> &'a nianova_ext_sdk::OcrEngineInfo {
    engines
        .iter()
        .find(|e| e.id == id)
        .unwrap_or_else(|| panic!("engine {id} missing from {engines:?}"))
}

fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn sha256_hex(bytes: &[u8]) -> &'static str {
    Box::leak(hex_lower(&Sha256::digest(bytes)).into_boxed_str())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn model_specs_lookup_matches_public_constants() {
    let specs = builtin_model_specs();
    assert_eq!(specs.len(), 2);
    for spec in specs {
        assert_eq!(find_model_spec(spec.id).map(|s| s.id), Some(spec.id));
        assert_eq!(spec.required_paths(), REQUIRED_MODEL_FILES.to_vec());
    }
    assert!(find_model_spec("system").is_none());
    assert!(find_model_spec("../escape").is_none());
}

#[test]
fn system_engine_status_reflects_available_languages() {
    let root = TempRoot::new();
    let dirs = root.dirs();

    let with_lang = MockSystemOcr::with_languages(&["auto", "zh-Hans-CN"]);
    let manager = OcrManager::new(with_lang, dirs.clone());
    assert_eq!(manager.dirs(), &dirs);
    assert_eq!(nianova_ocr::DEFAULT_IDLE_TTL.as_secs(), 120);
    let engines = manager.list_engines();
    assert_eq!(engines.len(), 3);
    assert_eq!(engines[0].id, "system");
    assert_eq!(engines[0].status, OcrEngineStatus::Ready);
    assert!(!engines[0].requires_model);
    assert_eq!(engines[0].languages.len(), 2);
    assert!(
        !ort_runtime_initialized(),
        "listing engines must not load ort"
    );

    let no_lang = MockSystemOcr::with_languages(&[]);
    let manager_unavail = OcrManager::new(no_lang, dirs);
    let engines = manager_unavail.list_engines();
    match &engine_by_id(&engines, "system").status {
        OcrEngineStatus::Unavailable { reason } => assert!(!reason.is_empty()),
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[test]
fn local_model_status_requires_all_model_files_and_accounts_for_runtime_bytes() {
    let root = TempRoot::new();
    let dirs = root.dirs();
    let manager = OcrManager::new(MockSystemOcr::with_languages(&["auto"]), dirs.clone());

    // Runtime not installed yet: required_bytes = model + runtime.
    for spec in builtin_model_specs() {
        let info = engine_by_id(&manager.list_engines(), spec.id).clone();
        assert!(info.requires_model);
        assert_eq!(info.installed_bytes, None);
        assert_eq!(
            info.status,
            OcrEngineStatus::MissingModel {
                required_bytes: spec.estimated_bytes + RUNTIME_SPEC.estimated_bytes
            }
        );
    }

    // Only manifest.json + model.bin is not a valid model installation.
    install_manifest_only_model(&dirs, "ppocr-v6-tiny");
    let info = engine_by_id(&manager.list_engines(), "ppocr-v6-tiny").clone();
    assert_eq!(info.installed_bytes, None);
    assert!(matches!(info.status, OcrEngineStatus::MissingModel { .. }));

    // 3 of 4 required files + manifest still not installed.
    let dir = dirs.models_dir.join("ppocr-v6-tiny");
    for rel in &REQUIRED_MODEL_FILES[..3] {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"partial").unwrap();
    }
    assert!(matches!(
        engine_by_id(&manager.list_engines(), "ppocr-v6-tiny").status,
        OcrEngineStatus::MissingModel { .. }
    ));

    // Runtime becomes ready -> required_bytes for still-missing models drops to model-only bytes.
    install_fake_runtime(&dirs);
    assert!(is_runtime_ready(&dirs.runtime_dir, &RUNTIME_SPEC));
    let list = manager.list_engines();
    let small = engine_by_id(&list, "ppocr-v6-small");
    assert_eq!(
        small.status,
        OcrEngineStatus::MissingModel {
            required_bytes: builtin_model_specs()[1].estimated_bytes
        }
    );

    // Completing all 4 required files -> Ready and exact installed_bytes on disk.
    fs::remove_file(dir.join("model.bin")).unwrap();
    let expected_bytes = install_complete_model(&dirs, &builtin_model_specs()[0]);
    let list = manager.list_engines();
    let tiny = engine_by_id(&list, "ppocr-v6-tiny");
    assert_eq!(tiny.status, OcrEngineStatus::Ready);
    assert_eq!(tiny.installed_bytes, Some(expected_bytes));
    let small = engine_by_id(&list, "ppocr-v6-small");
    assert!(matches!(small.status, OcrEngineStatus::MissingModel { .. }));

    assert!(!ort_runtime_initialized());
}

#[test]
fn runtime_incomplete_with_installed_model_files_is_not_reported_ready() {
    let root = TempRoot::new();
    let dirs = root.dirs();
    let manager = OcrManager::new(MockSystemOcr::with_languages(&["auto"]), dirs.clone());
    install_complete_model(&dirs, &builtin_model_specs()[0]);

    // Model files exist, but shared runtime directory is completely missing.
    let tiny = engine_by_id(&manager.list_engines(), "ppocr-v6-tiny").clone();
    assert!(
        !matches!(tiny.status, OcrEngineStatus::Ready),
        "model whose shared ONNX Runtime is missing must not report Ready (status={:?})",
        tiny.status
    );
    assert!(!ort_runtime_initialized());
}

#[test]
fn recognize_routes_system_models_and_unknown_engines() {
    let root = TempRoot::new();
    let dirs = root.dirs();
    let system = MockSystemOcr::with_languages(&["auto"]);
    let manager = OcrManager::new(system.clone(), dirs.clone());

    // None and Some("system") go straight to system backend.
    let r1 = manager.recognize(request(None)).unwrap();
    assert_eq!(r1.text, "sys-8x6");
    let r2 = manager.recognize(request(Some("system"))).unwrap();
    assert_eq!(r2.text, "sys-8x6");
    assert_eq!(system.call_count(), 2);

    // Model not downloaded yet -> exact InvalidInput message.
    let err = manager
        .recognize(request(Some("ppocr-v6-tiny")))
        .expect_err("missing model must fail");
    assert!(
        matches!(err, NianovaError::InvalidInput(ref msg) if msg == "所选 OCR 模型尚未下载，请先下载模型"),
        "unexpected error: {err:?}"
    );

    // Partial placeholder (manifest + model.bin) is also treated as not installed.
    install_manifest_only_model(&dirs, "ppocr-v6-tiny");
    let err = manager
        .recognize(request(Some("ppocr-v6-tiny")))
        .expect_err("partial model must fail");
    assert!(
        matches!(err, NianovaError::InvalidInput(ref msg) if msg == "所选 OCR 模型尚未下载，请先下载模型"),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        system.call_count(),
        2,
        "model failure must not call system OCR"
    );

    // Complete model files but missing runtime -> fails cleanly before loading ort DLL.
    install_complete_model(&dirs, &builtin_model_specs()[0]);
    let err = manager
        .recognize(request(Some("ppocr-v6-tiny")))
        .expect_err("missing runtime must fail");
    assert!(
        matches!(err, NianovaError::Platform(ref msg) if msg.contains("ONNX Runtime")),
        "unexpected error: {err:?}"
    );
    assert!(
        !ort_runtime_initialized(),
        "failed precheck must not initialize onnxruntime"
    );

    // Unknown engine id -> InvalidInput.
    let err = manager
        .recognize(request(Some("no-such-engine")))
        .expect_err("unknown engine must fail");
    assert!(matches!(err, NianovaError::InvalidInput(_)), "got {err:?}");
}

#[test]
fn model_mutations_reject_system_and_traversal_ids_without_touching_files() {
    let root = TempRoot::new();
    let dirs = root.dirs();
    fs::create_dir_all(&dirs.models_dir).unwrap();

    // Trap directory outside models_dir that "../escape" would resolve to.
    let trap_dir = root.path().join("escape");
    fs::create_dir_all(&trap_dir).unwrap();
    fs::write(trap_dir.join("manifest.json"), b"keep-me").unwrap();
    fs::write(trap_dir.join("payload.bin"), b"do-not-delete").unwrap();
    let sentinel = root.path().join("sentinel.txt");
    fs::write(&sentinel, b"sentinel").unwrap();

    // Point downloaders at a closed loopback port so a valid start attempt stays fully offline.
    let closed_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let url: &'static str = leak_str(format!("http://127.0.0.1:{closed_port}/unreachable.bin"));
    let urls: &'static [&'static str] = Box::leak(vec![url].into_boxed_slice());
    let artifacts: &'static [ArtifactSpec] = Box::leak(
        REQUIRED_MODEL_FILES
            .iter()
            .map(|rel| ArtifactSpec {
                relative_path: rel,
                urls,
                expected_size: 128,
                sha256: sha256_hex(&[0u8; 128]),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let tiny_spec = ModelSpec {
        id: "ppocr-v6-tiny",
        display_name: "Tiny",
        description: "offline test",
        estimated_bytes: 512,
        files: artifacts,
    };
    let runtime_spec = RuntimeSpec {
        version: RUNTIME_SPEC.version,
        estimated_bytes: 128,
        urls,
        expected_size: 128,
        sha256: sha256_hex(&[1u8; 128]),
    };

    let manager = OcrManager::new(MockSystemOcr::with_languages(&["auto"]), dirs.clone());
    manager.configure_downloader(vec![tiny_spec], runtime_spec, true);

    for bad_id in [
        "system",
        "../escape",
        "..\\escape",
        "../../sentinel.txt",
        "",
        "unknown-model",
        "ppocr-v6-tiny/..",
    ] {
        assert!(
            matches!(
                manager.start_model_download(bad_id),
                Err(NianovaError::InvalidInput(_))
            ),
            "start_model_download({bad_id:?}) should return InvalidInput"
        );
        assert!(
            matches!(
                manager.cancel_model_download(bad_id),
                Err(NianovaError::InvalidInput(_))
            ),
            "cancel_model_download({bad_id:?}) should return InvalidInput"
        );
        assert!(
            matches!(
                manager.delete_model(bad_id),
                Err(NianovaError::InvalidInput(_))
            ),
            "delete_model({bad_id:?}) should return InvalidInput"
        );
    }

    assert!(trap_dir.join("manifest.json").exists());
    assert!(trap_dir.join("payload.bin").exists());
    assert!(sentinel.exists());

    // Valid ID is accepted (returns Ok and starts async job), which fails offline and
    // settles back to MissingModel without leaving temp artifacts.
    assert!(manager.start_model_download("ppocr-v6-tiny").is_ok());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = engine_by_id(&manager.list_engines(), "ppocr-v6-tiny")
            .status
            .clone();
        let tmp_clean = match fs::read_dir(&dirs.temp_dir) {
            Ok(mut it) => it.next().is_none(),
            Err(_) => true,
        };
        if matches!(status, OcrEngineStatus::MissingModel { .. }) && tmp_clean {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "download did not settle: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(manager.cancel_model_download("ppocr-v6-tiny").is_ok());
    assert!(manager.delete_model("ppocr-v6-tiny").is_ok());
}

#[test]
fn delete_model_removes_directory_updates_status_notifies_and_is_idempotent() {
    let root = TempRoot::new();
    let dirs = root.dirs();
    let tiny_spec = builtin_model_specs()[0];
    let small_spec = builtin_model_specs()[1];
    install_complete_model(&dirs, &tiny_spec);
    install_complete_model(&dirs, &small_spec);
    install_fake_runtime(&dirs);
    let manager = OcrManager::new(MockSystemOcr::with_languages(&["auto"]), dirs.clone());

    let hits = Arc::new(AtomicUsize::new(0));
    let _sub = manager
        .subscribe_status({
            let hits = Arc::clone(&hits);
            Arc::new(move || {
                hits.fetch_add(1, Ordering::SeqCst);
            })
        })
        .unwrap();

    assert_eq!(
        engine_by_id(&manager.list_engines(), "ppocr-v6-tiny").status,
        OcrEngineStatus::Ready
    );
    manager.delete_model("ppocr-v6-tiny").unwrap();
    assert!(!dirs.models_dir.join("ppocr-v6-tiny").exists());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let list = manager.list_engines();
    let tiny = engine_by_id(&list, "ppocr-v6-tiny");
    assert_eq!(
        tiny.status,
        OcrEngineStatus::MissingModel {
            required_bytes: tiny_spec.estimated_bytes
        }
    );
    assert_eq!(tiny.installed_bytes, None);
    // Sibling model and shared runtime remain intact.
    assert!(
        dirs.models_dir
            .join("ppocr-v6-small/rec/inference.onnx")
            .exists()
    );
    assert!(is_runtime_ready(&dirs.runtime_dir, &RUNTIME_SPEC));

    // Repeating delete on non-existent model succeeds (idempotent) and stays MissingModel.
    manager.delete_model("ppocr-v6-tiny").unwrap();
    assert!(matches!(
        engine_by_id(&manager.list_engines(), "ppocr-v6-tiny").status,
        OcrEngineStatus::MissingModel { .. }
    ));

    // Model id path being a plain file rather than a directory is cleaned up too.
    fs::write(dirs.models_dir.join("ppocr-v6-tiny"), b"not-a-dir").unwrap();
    manager.delete_model("ppocr-v6-tiny").unwrap();
    assert!(!dirs.models_dir.join("ppocr-v6-tiny").exists());
}

#[test]
fn subscription_drop_stops_callbacks_and_reentrant_callbacks_do_not_deadlock() {
    let root = TempRoot::new();
    let dirs = root.dirs();
    let manager = Arc::new(OcrManager::new(
        MockSystemOcr::with_languages(&["auto"]),
        dirs,
    ));

    let first = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));
    let sub1 = manager
        .subscribe_status({
            let first = Arc::clone(&first);
            Arc::new(move || {
                first.fetch_add(1, Ordering::SeqCst);
            })
        })
        .unwrap();
    let _sub2 = manager
        .subscribe_status({
            let second = Arc::clone(&second);
            Arc::new(move || {
                second.fetch_add(1, Ordering::SeqCst);
            })
        })
        .unwrap();

    manager.delete_model("ppocr-v6-tiny").unwrap();
    assert_eq!(first.load(Ordering::SeqCst), 1);
    assert_eq!(second.load(Ordering::SeqCst), 1);

    drop(sub1);
    // Also cancel_model_download for a valid model id notifies subscribers.
    manager.cancel_model_download("ppocr-v6-tiny").unwrap();
    assert_eq!(first.load(Ordering::SeqCst), 1, "dropped sub must not fire");
    assert_eq!(second.load(Ordering::SeqCst), 2);

    // Reentrant subscription + list_engines + unload_session inside a status callback must not deadlock.
    let reentrant_fired = Arc::new(AtomicUsize::new(0));
    let extra_subs: Arc<Mutex<Vec<OcrStatusSubscription>>> = Arc::new(Mutex::new(Vec::new()));
    let weak_mgr: Weak<OcrManager> = Arc::downgrade(&manager);
    let _reentrant_sub = manager
        .subscribe_status({
            let reentrant_fired = Arc::clone(&reentrant_fired);
            let extra_subs = Arc::clone(&extra_subs);
            Arc::new(move || {
                reentrant_fired.fetch_add(1, Ordering::SeqCst);
                if let Some(mgr) = weak_mgr.upgrade() {
                    let _engines = mgr.list_engines();
                    mgr.unload_session();
                    if let Ok(inner) = mgr.subscribe_status(Arc::new(|| {})) {
                        extra_subs.lock().unwrap().push(inner);
                    }
                }
            })
        })
        .unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker_mgr = Arc::clone(&manager);
    std::thread::spawn(move || {
        let _ = worker_mgr.cancel_model_download("ppocr-v6-tiny");
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reentrant callback deadlocked on OcrManager lock");
    assert_eq!(reentrant_fired.load(Ordering::SeqCst), 1);

    drop(_reentrant_sub);
}

/// Mock backend whose language list can change at runtime and counts `available_languages` calls.
struct MutableCountingSystemOcr {
    state: std::sync::Mutex<(Vec<OcrLanguageInfo>, usize)>,
}

impl MutableCountingSystemOcr {
    fn new(tags: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new((Self::langs(tags), 0)),
        })
    }

    fn langs(tags: &[&str]) -> Vec<OcrLanguageInfo> {
        tags.iter()
            .map(|tag| OcrLanguageInfo {
                tag: (*tag).to_owned(),
                display_name: format!("Lang {tag}"),
            })
            .collect()
    }

    fn set_languages(&self, tags: &[&str]) {
        self.state.lock().unwrap().0 = Self::langs(tags);
    }

    fn available_calls(&self) -> usize {
        self.state.lock().unwrap().1
    }
}

impl SystemOcrBackend for MutableCountingSystemOcr {
    fn available_languages(&self) -> Vec<OcrLanguageInfo> {
        let mut state = self.state.lock().unwrap();
        state.1 += 1;
        state.0.clone()
    }

    fn recognize(
        &self,
        image: &OcrImage,
        language: Option<&str>,
    ) -> nianova_ext_sdk::Result<OcrResult> {
        Ok(OcrResult {
            engine_id: "system".into(),
            language: language.map(str::to_owned),
            text: format!("counting-{}x{}", image.width, image.height),
            lines: Vec::new(),
            elapsed_ms: 1,
        })
    }
}

fn system_lang_tags(manager: &OcrManager) -> Vec<String> {
    manager
        .list_engines()
        .into_iter()
        .find(|e| e.id == "system")
        .map(|e| e.languages.into_iter().map(|l| l.tag).collect())
        .unwrap_or_default()
}

#[test]
fn system_languages_cache_hits_within_window_and_invalidate_refreshes_new_pack() {
    let root = TempRoot::new();
    let mock = MutableCountingSystemOcr::new(&["auto", "zh-Hans"]);
    let manager = OcrManager::new(mock.clone(), root.dirs());

    assert_eq!(system_lang_tags(&manager), vec!["auto", "zh-Hans"]);
    let _ = system_lang_tags(&manager);
    let _ = manager.list_engines();
    assert_eq!(
        mock.available_calls(),
        1,
        "repeated queries inside TTL must only call available_languages once"
    );

    // Simulate installing an en-US OCR pack while running: cached window still serves old list.
    mock.set_languages(&["auto", "zh-Hans", "en-US"]);
    let cached = system_lang_tags(&manager);
    assert!(!cached.iter().any(|t| t == "en-US"));
    assert_eq!(mock.available_calls(), 1);

    // Explicit invalidation picks up en-US immediately without waiting for TTL expiry.
    manager.invalidate_system_languages_cache();
    let refreshed = system_lang_tags(&manager);
    assert!(refreshed.iter().any(|t| t == "en-US"));
    assert_eq!(mock.available_calls(), 2);
}

#[test]
fn system_languages_custom_ttl_expiry_and_zero_ttl_behavior() {
    let root = TempRoot::new();
    let mock = MutableCountingSystemOcr::new(&["auto", "zh-Hans"]);
    let manager = OcrManager::new(mock.clone(), root.dirs())
        .with_system_languages_cache_ttl(Duration::from_millis(250));

    assert_eq!(manager.list_engines().len(), 3);
    assert_eq!(mock.available_calls(), 1);
    mock.set_languages(&["auto", "zh-Hans", "en-US"]);

    std::thread::sleep(Duration::from_millis(100));
    let _ = manager.list_engines();
    assert_eq!(mock.available_calls(), 1, "must still be cached inside TTL");

    std::thread::sleep(Duration::from_millis(250));
    let tags: Vec<String> = engine_by_id(&manager.list_engines(), "system")
        .languages
        .iter()
        .map(|l| l.tag.clone())
        .collect();
    assert_eq!(
        mock.available_calls(),
        2,
        "expired TTL must re-query backend"
    );
    assert!(tags.iter().any(|t| t == "en-US"));

    // TTL = 0 disables caching.
    manager.set_system_languages_cache_ttl(Duration::ZERO);
    let _ = manager.list_engines();
    let _ = manager.list_engines();
    assert_eq!(mock.available_calls(), 4);
}

#[test]
fn system_languages_default_ttl_expires_after_five_seconds() {
    let root = TempRoot::new();
    let mock = MutableCountingSystemOcr::new(&["auto", "zh-Hans"]);
    let manager = OcrManager::new(mock.clone(), root.dirs());

    let _ = manager.list_engines();
    assert_eq!(mock.available_calls(), 1);

    std::thread::sleep(Duration::from_millis(1000));
    let _ = manager.list_engines();
    assert_eq!(
        mock.available_calls(),
        1,
        "default cache must not expire after only 1s (expected ~5s TTL)"
    );

    std::thread::sleep(Duration::from_millis(4300));
    let _ = manager.list_engines();
    assert_eq!(
        mock.available_calls(),
        2,
        "default cache should have expired after ~5.3s"
    );
}

#[test]
fn model_specs_stay_two_and_offline_languages_advertise_zh_en_auto() {
    assert_eq!(
        nianova_ocr::MODEL_SPECS.len(),
        2,
        "must not add extra offline models"
    );
    assert_eq!(builtin_model_specs().len(), 2);

    let root = TempRoot::new();
    let manager = OcrManager::new(
        MutableCountingSystemOcr::new(&["auto", "zh-Hans"]),
        root.dirs(),
    );
    let engines = manager.list_engines();
    let local: Vec<_> = engines.iter().filter(|e| e.requires_model).collect();
    assert_eq!(local.len(), 2);
    for model in local {
        assert_eq!(
            model.languages.len(),
            1,
            "offline model has single auto tag"
        );
        assert_eq!(model.languages[0].tag, "auto");
        assert_eq!(model.languages[0].display_name, "自动（中文 / 英文）");
        assert!(
            model.description.contains("中文") && model.description.contains("英文"),
            "model description should advertise zh/en support: {}",
            model.description
        );
    }
}
