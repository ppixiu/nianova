//! Lazy-loading and idle-session lifecycle checks that never load a real onnxruntime.dll.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nianova_ext_sdk::{HostOcr, NianovaError, OcrImage, OcrLanguageInfo, OcrRequest, OcrResult};
use nianova_ocr::{
    DEFAULT_IDLE_TTL, OcrManager, OcrStorageDirs, init_ort_runtime, ort_runtime_initialized,
};
use nianova_platform::SystemOcrBackend;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("nianova-ocr-lifecycle-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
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

struct StubSys;

impl SystemOcrBackend for StubSys {
    fn available_languages(&self) -> Vec<OcrLanguageInfo> {
        vec![OcrLanguageInfo {
            tag: "zh-Hans-CN".into(),
            display_name: "Chinese".into(),
        }]
    }

    fn recognize(
        &self,
        _image: &OcrImage,
        _language: Option<&str>,
    ) -> nianova_ext_sdk::Result<OcrResult> {
        Ok(OcrResult {
            engine_id: "system".into(),
            language: Some("zh-Hans-CN".into()),
            text: "ok".into(),
            lines: Vec::new(),
            elapsed_ms: 1,
        })
    }
}

#[test]
fn list_engines_and_lifecycle_operations_never_load_onnxruntime_early() {
    assert!(!ort_runtime_initialized());
    assert_eq!(DEFAULT_IDLE_TTL, Duration::from_secs(120));

    let root = TempRoot::new();
    let mgr = OcrManager::with_idle_ttl(Arc::new(StubSys), root.dirs(), Duration::from_millis(50));
    assert!(!mgr.is_session_loaded());
    assert!(mgr.loaded_session_engine_id().is_none());

    // System OCR path never initializes local ONNX runtime.
    let res = mgr
        .recognize(OcrRequest {
            image: OcrImage::new(4, 4, vec![0u8; 64]).unwrap(),
            engine_id: Some("system".into()),
            language: Some("auto".into()),
        })
        .unwrap();
    assert_eq!(res.text, "ok");
    assert!(!ort_runtime_initialized());

    // Idle TTL setters / builder override / unload_session are safe and deadlock-free,
    // including concurrent unload_session calls and callback reentrancy.
    mgr.set_idle_ttl(Duration::from_secs(120));
    mgr.set_idle_ttl(Duration::from_millis(10));
    let mgr = Arc::new(mgr.with_idle_timeout(Duration::from_secs(120)));
    assert!(!mgr.is_session_loaded());

    let _sub = mgr
        .subscribe_status({
            let weak = Arc::downgrade(&mgr);
            Arc::new(move || {
                if let Some(m) = weak.upgrade() {
                    m.unload_session();
                    let _ = m.list_engines();
                    m.set_idle_ttl(Duration::from_secs(120));
                }
            })
        })
        .unwrap();

    // Trigger notifications via delete_model (no model installed -> idempotent Ok).
    mgr.delete_model("ppocr-v6-tiny").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    for _ in 0..8 {
        let m = Arc::clone(&mgr);
        let tx = tx.clone();
        std::thread::spawn(move || {
            for _ in 0..50 {
                m.unload_session();
                let _ = m.list_engines();
                m.set_idle_ttl(Duration::from_secs(120));
            }
            let _ = tx.send(());
        });
    }
    for _ in 0..8 {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("concurrent unload_session/list_engines deadlocked");
    }

    assert!(!mgr.is_session_loaded());
    assert!(
        !ort_runtime_initialized(),
        "list/unload must not load onnxruntime.dll"
    );
    assert!(!root.dirs().models_dir.exists());
}

#[test]
fn init_ort_runtime_missing_dll_fails_without_poisoning_once_lock() {
    assert!(!ort_runtime_initialized());
    let bogus = Path::new("Z:/definitely-missing-nianova-test/onnxruntime.dll");
    let err = init_ort_runtime(bogus).expect_err("nonexistent DLL must fail to load");
    assert!(
        matches!(err, NianovaError::Platform(_)),
        "unexpected err: {err:?}"
    );
    assert!(
        !ort_runtime_initialized(),
        "failed init must leave runtime uninitialized so a later valid path can initialize"
    );
}
