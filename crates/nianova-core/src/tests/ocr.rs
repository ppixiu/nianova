use std::sync::mpsc;
use std::time::Duration;

use nianova_ext_sdk::{
    HostOcr, OcrEngineInfo, OcrEngineStatus, OcrImage, OcrLanguageInfo, OcrRequest, OcrResult,
    OcrStatusSubscription,
};

use super::*;

fn sample_ocr_engines() -> Vec<OcrEngineInfo> {
    vec![OcrEngineInfo {
        id: "system".into(),
        display_name: "系统 OCR".into(),
        description: "mock".into(),
        requires_model: false,
        installed_bytes: None,
        status: OcrEngineStatus::Ready,
        languages: vec![OcrLanguageInfo {
            tag: "auto".into(),
            display_name: "自动".into(),
        }],
    }]
}

fn sample_ocr_request() -> OcrRequest {
    OcrRequest {
        image: OcrImage::new(1, 1, vec![255, 255, 255, 255]).unwrap(),
        engine_id: Some("system".into()),
        language: Some("auto".into()),
    }
}

#[derive(Default)]
struct MockOcrState {
    engine_calls: usize,
    recognize_requests: Vec<(Option<String>, Option<String>)>,
    model_ops: Vec<String>,
    subscribe_calls: usize,
    callbacks: BTreeMap<usize, Arc<dyn Fn() + Send + Sync>>,
    next_callback_id: usize,
    cancel_calls: usize,
}

#[derive(Default)]
struct MockOcr {
    state: Arc<Mutex<MockOcrState>>,
}

impl MockOcr {
    fn fire_callbacks(&self) {
        let callbacks: Vec<_> = self.state.lock().callbacks.values().cloned().collect();
        for callback in callbacks {
            callback();
        }
    }

    fn callback_count(&self) -> usize {
        self.state.lock().callbacks.len()
    }
}

impl HostOcr for MockOcr {
    fn list_engines(&self) -> Vec<OcrEngineInfo> {
        self.state.lock().engine_calls += 1;
        sample_ocr_engines()
    }

    fn recognize(&self, request: OcrRequest) -> Result<OcrResult> {
        self.state
            .lock()
            .recognize_requests
            .push((request.engine_id, request.language));
        Ok(OcrResult {
            engine_id: "system".into(),
            language: Some("zh-Hans-CN".into()),
            text: "识别文本".into(),
            lines: Vec::new(),
            elapsed_ms: 5,
        })
    }

    fn start_model_download(&self, engine_id: &str) -> Result<()> {
        self.state
            .lock()
            .model_ops
            .push(format!("start:{engine_id}"));
        Ok(())
    }

    fn cancel_model_download(&self, engine_id: &str) -> Result<()> {
        self.state
            .lock()
            .model_ops
            .push(format!("cancel:{engine_id}"));
        Ok(())
    }

    fn delete_model(&self, engine_id: &str) -> Result<()> {
        self.state
            .lock()
            .model_ops
            .push(format!("delete:{engine_id}"));
        Ok(())
    }

    fn subscribe_status(
        &self,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<OcrStatusSubscription> {
        let mut state = self.state.lock();
        state.subscribe_calls += 1;
        let id = state.next_callback_id;
        state.next_callback_id += 1;
        state.callbacks.insert(id, on_change);
        let shared = Arc::clone(&self.state);
        Ok(OcrStatusSubscription::new(move || {
            let mut guard = shared.lock();
            guard.callbacks.remove(&id);
            guard.cancel_calls += 1;
        }))
    }
}

struct OcrProbeExtension {
    manifest: ExtensionManifest,
    handle: Arc<Mutex<Option<Arc<dyn HostOcr>>>>,
    captured_error: Arc<Mutex<Option<String>>>,
    propagate_activation_error: bool,
}

impl NianovaExtension for OcrProbeExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        match host.ocr() {
            Ok(handle) => *self.handle.lock() = Some(handle),
            Err(err) => {
                let message = err.to_string();
                *self.captured_error.lock() = Some(message);
                if self.propagate_activation_error {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

struct OcrProbeHandles {
    handle: Arc<Mutex<Option<Arc<dyn HostOcr>>>>,
    error: Arc<Mutex<Option<String>>>,
}

fn register_ocr_probe(
    manager: &mut ExtensionManager,
    id: &str,
    permitted: bool,
    propagate_activation_error: bool,
) -> OcrProbeHandles {
    let mut manifest = make_manifest(id, ExtensionKind::OfficialExtension);
    if permitted {
        manifest.permissions.push(Permission::Ocr);
    }
    let handles = OcrProbeHandles {
        handle: Arc::new(Mutex::new(None)),
        error: Arc::new(Mutex::new(None)),
    };
    manager
        .register(Box::new(OcrProbeExtension {
            manifest,
            handle: Arc::clone(&handles.handle),
            captured_error: Arc::clone(&handles.error),
            propagate_activation_error,
        }))
        .unwrap();
    handles
}

#[test]
fn ocr_without_permission_is_denied() {
    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    let mock = Arc::new(MockOcr::default());
    manager.set_ocr_backend(mock.clone());

    // Swallow error in activate so extension stays active; proves denial is permission-specific.
    let probes = register_ocr_probe(&mut manager, "ocr.denied", false, false);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(manager.is_active("ocr.denied"));
    assert!(probes.handle.lock().is_none());
    let error = probes
        .error
        .lock()
        .clone()
        .expect("permission error captured");
    assert!(
        error.contains("permission denied"),
        "unexpected error: {error}"
    );
    assert!(
        error.contains("Ocr"),
        "error should mention Ocr permission: {error}"
    );
    assert_eq!(mock.state.lock().engine_calls, 0);
}

#[test]
fn ocr_without_backend_returns_platform_error() {
    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    // No set_ocr_backend call.
    let probes = register_ocr_probe(&mut manager, "ocr.nobackend", true, false);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(manager.is_active("ocr.nobackend"));
    assert!(probes.handle.lock().is_none());
    let error = probes
        .error
        .lock()
        .clone()
        .expect("platform error captured");
    assert!(
        error.contains("platform error"),
        "unexpected error: {error}"
    );
}

#[test]
fn ocr_methods_pass_through_and_old_generations_are_revoked() {
    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    let mock = Arc::new(MockOcr::default());
    manager.set_ocr_backend(mock.clone());

    let probes = register_ocr_probe(&mut manager, "ocr.ok", true, true);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let old = probes.handle.lock().clone().expect("ocr handle captured");

    // Normal passthrough for all 6 methods.
    let engines = old.list_engines();
    assert_eq!(engines.len(), 1);
    assert_eq!(engines[0].id, "system");

    let result = old.recognize(sample_ocr_request()).unwrap();
    assert_eq!(result.text, "识别文本");
    assert_eq!(result.engine_id, "system");

    old.start_model_download("ppocr-v6-tiny").unwrap();
    old.cancel_model_download("ppocr-v6-tiny").unwrap();
    old.delete_model("ppocr-v6-tiny").unwrap();

    let events = Arc::new(AtomicUsize::new(0));
    let sub = old
        .subscribe_status({
            let events = Arc::clone(&events);
            Arc::new(move || {
                events.fetch_add(1, Ordering::SeqCst);
            })
        })
        .unwrap();
    assert_eq!(mock.callback_count(), 1);
    mock.fire_callbacks();
    assert_eq!(events.load(Ordering::SeqCst), 1);

    {
        let state = mock.state.lock();
        assert_eq!(state.engine_calls, 1);
        assert_eq!(
            state.recognize_requests.as_slice(),
            &[(Some("system".into()), Some("auto".into()))]
        );
        assert_eq!(
            state.model_ops.as_slice(),
            &[
                "start:ppocr-v6-tiny".to_owned(),
                "cancel:ppocr-v6-tiny".to_owned(),
                "delete:ppocr-v6-tiny".to_owned(),
            ]
        );
    }

    drop(sub);
    assert_eq!(mock.state.lock().cancel_calls, 1);
    assert_eq!(mock.callback_count(), 0);

    // Disable revokes old handle.
    manager.set_enabled("ocr.ok", false).unwrap();
    assert!(old.list_engines().is_empty());
    assert!(matches!(
        old.recognize(sample_ocr_request()),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        old.start_model_download("ppocr-v6-tiny"),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        old.cancel_model_download("ppocr-v6-tiny"),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        old.delete_model("ppocr-v6-tiny"),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        old.subscribe_status(Arc::new(|| {})),
        Err(NianovaError::PermissionDenied(_))
    ));
    // Blocked before hitting the backend.
    assert_eq!(mock.state.lock().subscribe_calls, 1);

    // Re-enable creates a fresh generation; old generation stays revoked.
    manager.set_enabled("ocr.ok", true).unwrap();
    let current = probes.handle.lock().clone().unwrap();
    assert_ne!(Arc::as_ptr(&old), Arc::as_ptr(&current));
    assert_eq!(current.list_engines().len(), 1);
    assert!(current.recognize(sample_ocr_request()).is_ok());
    assert!(old.list_engines().is_empty());
    assert!(matches!(
        old.recognize(sample_ocr_request()),
        Err(NianovaError::PermissionDenied(_))
    ));

    // Revoking again revokes the second generation as well.
    manager.set_enabled("ocr.ok", false).unwrap();
    assert!(current.list_engines().is_empty());
    assert!(matches!(
        current.delete_model("ppocr-v6-tiny"),
        Err(NianovaError::PermissionDenied(_))
    ));
}

#[test]
fn failed_activation_revokes_captured_ocr_handle() {
    struct FailingOcrExtension {
        manifest: ExtensionManifest,
        handle: Arc<Mutex<Option<Arc<dyn HostOcr>>>>,
    }
    impl NianovaExtension for FailingOcrExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }
        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            *self.handle.lock() = Some(host.ocr()?);
            Err(NianovaError::Other("fail after grabbing ocr".into()))
        }
        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    manager.set_ocr_backend(Arc::new(MockOcr::default()));
    let mut manifest = make_manifest("ocr.rollback", ExtensionKind::OfficialExtension);
    manifest.permissions.push(Permission::Ocr);
    let handle = Arc::new(Mutex::new(None));
    manager
        .register(Box::new(FailingOcrExtension {
            manifest,
            handle: Arc::clone(&handle),
        }))
        .unwrap();
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let captured = handle.lock().clone().unwrap();
    assert!(captured.list_engines().is_empty());
    assert!(matches!(
        captured.recognize(sample_ocr_request()),
        Err(NianovaError::PermissionDenied(_))
    ));
}

struct BlockingSubscribeOcr {
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
    dropped_subscriptions: Arc<AtomicUsize>,
    active_in_backend: Arc<AtomicUsize>,
}

impl HostOcr for BlockingSubscribeOcr {
    fn list_engines(&self) -> Vec<OcrEngineInfo> {
        sample_ocr_engines()
    }
    fn recognize(&self, _request: OcrRequest) -> Result<OcrResult> {
        Ok(OcrResult {
            engine_id: "system".into(),
            language: None,
            text: String::new(),
            lines: Vec::new(),
            elapsed_ms: 0,
        })
    }
    fn start_model_download(&self, _engine_id: &str) -> Result<()> {
        Ok(())
    }
    fn cancel_model_download(&self, _engine_id: &str) -> Result<()> {
        Ok(())
    }
    fn delete_model(&self, _engine_id: &str) -> Result<()> {
        Ok(())
    }

    fn subscribe_status(
        &self,
        _on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<OcrStatusSubscription> {
        self.entered.send(()).unwrap();
        self.release
            .lock()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        self.active_in_backend.fetch_add(1, Ordering::SeqCst);
        let active = Arc::clone(&self.active_in_backend);
        let dropped = Arc::clone(&self.dropped_subscriptions);
        Ok(OcrStatusSubscription::new(move || {
            active.fetch_sub(1, Ordering::SeqCst);
            dropped.fetch_add(1, Ordering::SeqCst);
        }))
    }
}

#[test]
fn subscribe_status_postcheck_revocation_unregisters_backend_subscription() {
    let (_dir, storage) = open_test_storage();
    let mut manager = ExtensionManager::new(storage, EventBus::new());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let dropped = Arc::new(AtomicUsize::new(0));
    let active_in_backend = Arc::new(AtomicUsize::new(0));
    manager.set_ocr_backend(Arc::new(BlockingSubscribeOcr {
        entered: entered_tx,
        release: Mutex::new(release_rx),
        dropped_subscriptions: Arc::clone(&dropped),
        active_in_backend: Arc::clone(&active_in_backend),
    }));

    let probes = register_ocr_probe(&mut manager, "ocr.subrace", true, true);
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let ocr = probes.handle.lock().clone().unwrap();

    let worker = std::thread::spawn(move || ocr.subscribe_status(Arc::new(|| {})));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Disable extension while inner subscribe_status is in flight.
    manager.set_enabled("ocr.subrace", false).unwrap();
    release_tx.send(()).unwrap();

    let outcome = worker.join().unwrap();
    assert!(
        matches!(outcome, Err(NianovaError::PermissionDenied(_))),
        "expected PermissionDenied from post-check, got {outcome:?}"
    );
    // The inner backend subscription created before post-check must have been dropped exactly once.
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert_eq!(active_in_backend.load(Ordering::SeqCst), 0);
}
