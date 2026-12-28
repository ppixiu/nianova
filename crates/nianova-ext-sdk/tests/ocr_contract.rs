//! Contract tests for OCR value types, permissions, and RAII subscription handles.

use std::fmt::Debug;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nianova_ext_sdk::{
    MAX_CAPTURE_PIXELS, NianovaError, OCR_ENGINE_SYSTEM, OcrEngineInfo, OcrEngineStatus, OcrImage,
    OcrLanguageInfo, OcrLine, OcrRect, OcrRequest, OcrResult, OcrStatusSubscription, OcrWord,
    Permission,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

fn assert_json_roundtrip<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let json = serde_json::to_string(value).expect("serialize OCR value");
    let decoded: T = serde_json::from_str(&json).expect("deserialize OCR value");
    assert_eq!(&decoded, value, "roundtrip mismatch for {json}");
}

#[test]
fn permission_ocr_label_is_chinese_ocr_text() {
    assert_eq!(Permission::Ocr.label(), "文字识别 (OCR)");
}

#[test]
fn ocr_image_new_accepts_valid_sizes() {
    for (w, h) in [(1u32, 1u32), (3, 2), (159, 119), (160, 120), (640, 480)] {
        let rgba = vec![7u8; (w * h * 4) as usize];
        let image = OcrImage::new(w, h, rgba.clone()).expect("valid OcrImage");
        assert_eq!(image.width, w);
        assert_eq!(image.height, h);
        assert_eq!(image.rgba, rgba);
    }
}

#[test]
fn ocr_image_new_rejects_zero_dimensions() {
    for (w, h) in [(0u32, 1u32), (1, 0), (0, 0)] {
        let err = OcrImage::new(w, h, Vec::new()).expect_err("zero dimension must fail");
        assert!(
            matches!(err, NianovaError::InvalidInput(_)),
            "expected InvalidInput for {w}x{h}, got {err:?}"
        );
    }
}

#[test]
fn ocr_image_new_rejects_rgba_length_mismatch() {
    // 2x2 requires exactly 16 bytes.
    for len in [0usize, 12, 15, 17, 20, 32] {
        let err = OcrImage::new(2, 2, vec![0u8; len]).expect_err("mismatched rgba must fail");
        assert!(
            matches!(err, NianovaError::InvalidInput(_)),
            "expected InvalidInput for len={len}, got {err:?}"
        );
    }
}

#[test]
fn ocr_image_new_rejects_excessive_pixels_and_i32_edge_lengths() {
    let max_px = MAX_CAPTURE_PIXELS as u32;
    for (w, h) in [
        (max_px + 1, 1u32),
        (max_px / 2 + 1, 2),
        (8193, 8192), // 67,120,128 > 67,108,864
        (i32::MAX as u32, 1),
        (i32::MAX as u32 + 1, 1),
        (u32::MAX, 1),
        (1, u32::MAX),
    ] {
        let err = OcrImage::new(w, h, Vec::new()).expect_err("oversized image must fail");
        assert!(
            matches!(err, NianovaError::InvalidInput(_)),
            "expected InvalidInput for {w}x{h}, got {err:?}"
        );
    }
}

#[test]
fn ocr_image_debug_does_not_expand_pixels() {
    let image = OcrImage::new(64, 64, vec![0xAB; 64 * 64 * 4]).unwrap();
    let dbg = format!("{image:?}");
    assert!(dbg.contains("64"), "debug should include dimensions: {dbg}");
    assert!(
        dbg.contains("rgba_len"),
        "debug should include byte len: {dbg}"
    );
    assert!(
        !dbg.contains("171") && dbg.len() < 200,
        "debug must not dump pixel buffer: {dbg}"
    );

    let req_dbg = format!(
        "{:?}",
        OcrRequest {
            image,
            engine_id: Some(OCR_ENGINE_SYSTEM.to_owned()),
            language: None,
        }
    );
    assert!(!req_dbg.contains("171") && req_dbg.len() < 300);
}

#[test]
fn ocr_language_and_status_serde_roundtrip() {
    assert_json_roundtrip(&OcrLanguageInfo {
        tag: "zh-Hans-CN".into(),
        display_name: "中文（简体）".into(),
    });

    let statuses = [
        OcrEngineStatus::Ready,
        OcrEngineStatus::MissingModel {
            required_bytes: 20 * 1024 * 1024,
        },
        OcrEngineStatus::Downloading {
            downloaded_bytes: 123_456,
            total_bytes: 20_971_520,
        },
        OcrEngineStatus::Unavailable {
            reason: "未安装语言包".into(),
        },
    ];
    for status in &statuses {
        assert_json_roundtrip(status);
        let info = OcrEngineInfo {
            id: OCR_ENGINE_SYSTEM.into(),
            display_name: "系统 OCR".into(),
            description: "内置引擎".into(),
            requires_model: false,
            installed_bytes: None,
            status: status.clone(),
            languages: vec![OcrLanguageInfo {
                tag: "auto".into(),
                display_name: "自动".into(),
            }],
        };
        assert_json_roundtrip(&info);
    }

    let model_info = OcrEngineInfo {
        id: "ppocr-v6-tiny".into(),
        display_name: "PP-OCRv6 Tiny".into(),
        description: "本地模型".into(),
        requires_model: true,
        installed_bytes: Some(21_000_000),
        status: OcrEngineStatus::Ready,
        languages: Vec::new(),
    };
    assert_json_roundtrip(&model_info);
}

#[test]
fn ocr_geometry_and_result_serde_roundtrip() {
    let rect = OcrRect {
        x: 12.5,
        y: 3.25,
        width: 100.0,
        height: 20.5,
    };
    assert_json_roundtrip(&rect);

    let word = OcrWord {
        text: "你好".into(),
        bounds: rect.clone(),
    };
    assert_json_roundtrip(&word);

    let line = OcrLine {
        text: "你好世界".into(),
        bounds: OcrRect {
            x: 12.5,
            y: 3.25,
            width: 200.0,
            height: 20.5,
        },
        words: vec![
            word,
            OcrWord {
                text: "World".into(),
                bounds: OcrRect {
                    x: 50.0,
                    y: 0.0,
                    width: 10.0,
                    height: 12.0,
                },
            },
        ],
    };
    assert_json_roundtrip(&line);

    assert_json_roundtrip(&OcrResult {
        engine_id: OCR_ENGINE_SYSTEM.into(),
        language: Some("zh-Hans-CN".into()),
        text: "你好世界\nWorld".into(),
        lines: vec![line],
        elapsed_ms: 42,
    });
    assert_json_roundtrip(&OcrResult {
        engine_id: OCR_ENGINE_SYSTEM.into(),
        language: None,
        text: String::new(),
        lines: Vec::new(),
        elapsed_ms: 0,
    });
}

#[test]
fn ocr_status_subscription_drop_fires_exactly_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let sub = OcrStatusSubscription::new({
        let calls = Arc::clone(&calls);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(format!("{sub:?}").contains("active: true"));
    drop(sub);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn ocr_status_subscription_noop_drops_cleanly() {
    let sub = OcrStatusSubscription::noop();
    assert!(format!("{sub:?}").contains("active: false"));
    drop(sub);
}
