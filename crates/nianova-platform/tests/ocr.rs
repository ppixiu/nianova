//! Pure-function and Windows WinRT integration tests for platform OCR helpers.

use nianova_ext_sdk::{NianovaError, OcrImage, OcrRect};
use nianova_platform::{clean_winrt_line_words, preprocess_ocr_image};

fn solid_image(w: u32, h: u32, rgba: [u8; 4]) -> OcrImage {
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..w * h {
        buf.extend_from_slice(&rgba);
    }
    OcrImage::new(w, h, buf).unwrap()
}

fn pixel_at(image: &nianova_platform::PreparedOcrImage, x: u32, y: u32) -> [u8; 4] {
    assert!(x < image.width && y < image.height);
    let idx = ((y * image.width + x) * 4) as usize;
    [
        image.rgba[idx],
        image.rgba[idx + 1],
        image.rgba[idx + 2],
        image.rgba[idx + 3],
    ]
}

fn assert_rect_in_bounds(rect: &OcrRect, src_w: u32, src_h: u32) {
    assert!(
        rect.x.is_finite()
            && rect.y.is_finite()
            && rect.width.is_finite()
            && rect.height.is_finite(),
        "rect fields must be finite: {rect:?}"
    );
    assert!(
        rect.width >= 0.0 && rect.height >= 0.0,
        "non-negative size: {rect:?}"
    );
    assert!(
        rect.x >= 0.0 && rect.x <= src_w as f32,
        "x out of [0, {src_w}]: {rect:?}"
    );
    assert!(
        rect.y >= 0.0 && rect.y <= src_h as f32,
        "y out of [0, {src_h}]: {rect:?}"
    );
    assert!(
        rect.x + rect.width <= src_w as f32 + 0.01,
        "right edge beyond {src_w}: {rect:?}"
    );
    assert!(
        rect.y + rect.height <= src_h as f32 + 0.01,
        "bottom edge beyond {src_h}: {rect:?}"
    );
}

#[test]
fn small_images_are_upscaled_2x_with_white_16px_padding() {
    for (w, h) in [(159u32, 119u32), (159, 400), (300, 119)] {
        let image = solid_image(w, h, [10, 20, 30, 255]);
        let prepared = preprocess_ocr_image(&image, 2600).unwrap();
        assert_eq!(prepared.width, 2 * w + 32, "width for {w}x{h}");
        assert_eq!(prepared.height, 2 * h + 32, "height for {w}x{h}");
        assert!((prepared.scale - 2.0).abs() < f32::EPSILON);
        assert_eq!(prepared.pad_x, 16);
        assert_eq!(prepared.pad_y, 16);
        assert_eq!(
            prepared.rgba.len(),
            (prepared.width * prepared.height * 4) as usize
        );
        let white = [255u8, 255, 255, 255];
        assert_eq!(pixel_at(&prepared, 0, 0), white, "top-left corner");
        assert_eq!(
            pixel_at(&prepared, prepared.width - 1, 0),
            white,
            "top-right"
        );
        assert_eq!(
            pixel_at(&prepared, 0, prepared.height - 1),
            white,
            "bottom-left"
        );
        assert_eq!(
            pixel_at(&prepared, prepared.width - 1, prepared.height - 1),
            white,
            "bottom-right"
        );
        // Center pixel comes from solid source color.
        assert_eq!(
            pixel_at(&prepared, prepared.width / 2, prepared.height / 2),
            [10, 20, 30, 255]
        );
    }
}

#[test]
fn exact_160x120_threshold_is_not_upscaled_or_padded() {
    let image = solid_image(160, 120, [50, 100, 150, 255]);
    let prepared = preprocess_ocr_image(&image, 2600).unwrap();
    assert_eq!((prepared.width, prepared.height), (160, 120));
    assert_eq!(prepared.scale, 1.0);
    assert_eq!((prepared.pad_x, prepared.pad_y), (0, 0));
    assert_eq!(prepared.rgba, image.rgba);

    let mapped = prepared.map_rect_to_source(OcrRect {
        x: 10.0,
        y: 20.0,
        width: 30.0,
        height: 40.0,
    });
    assert!((mapped.x - 10.0).abs() < 1e-3);
    assert!((mapped.y - 20.0).abs() < 1e-3);
    assert!((mapped.width - 30.0).abs() < 1e-3);
    assert!((mapped.height - 40.0).abs() < 1e-3);
}

#[test]
fn oversized_images_downsample_to_max_dimension_without_padding() {
    let image = solid_image(4000, 2000, [200, 10, 10, 255]);
    let max_dim = 2600;
    let prepared = preprocess_ocr_image(&image, max_dim).unwrap();
    assert_eq!(prepared.width, 2600);
    assert_eq!(prepared.height, 1300);
    assert_eq!((prepared.pad_x, prepared.pad_y), (0, 0));
    assert!(prepared.width <= max_dim && prepared.height <= max_dim);
    assert_eq!(
        prepared.rgba.len(),
        (prepared.width * prepared.height * 4) as usize
    );
    assert!((prepared.scale - 0.65).abs() < 1e-3);

    // Portrait oversized.
    let tall = solid_image(2000, 5000, [0, 0, 0, 255]);
    let tall_p = preprocess_ocr_image(&tall, max_dim).unwrap();
    assert_eq!(tall_p.height, 2600);
    assert_eq!(tall_p.width, 1040);
    assert_eq!((tall_p.pad_x, tall_p.pad_y), (0, 0));
}

#[test]
fn narrow_tall_and_extreme_small_max_dimension_never_overflow_or_panic() {
    let narrow = solid_image(100, 3000, [1, 2, 3, 255]);
    let p = preprocess_ocr_image(&narrow, 2600).unwrap();
    assert!(p.width >= 1 && p.width <= 2600);
    assert!(p.height >= 1 && p.height <= 2600);
    assert_eq!(p.rgba.len(), (p.width * p.height * 4) as usize);

    for max_dim in [1u32, 2, 20, 31, 32, 33, 64] {
        for (w, h) in [
            (1u32, 1u32),
            (100, 3000),
            (159, 119),
            (160, 120),
            (500, 500),
        ] {
            let img = solid_image(w, h, [128, 128, 128, 255]);
            let prep = preprocess_ocr_image(&img, max_dim)
                .unwrap_or_else(|e| panic!("preprocess {w}x{h} max={max_dim} failed: {e}"));
            assert!(prep.width >= 1 && prep.width <= max_dim);
            assert!(prep.height >= 1 && prep.height <= max_dim);
            assert_eq!(prep.rgba.len(), (prep.width * prep.height * 4) as usize);
            assert_rect_in_bounds(
                &prep.map_rect_to_source(OcrRect {
                    x: -10.0,
                    y: 5.0,
                    width: 40.0,
                    height: f32::INFINITY,
                }),
                w,
                h,
            );
        }
    }

    assert!(matches!(
        preprocess_ocr_image(&solid_image(10, 10, [0; 4]), 0),
        Err(NianovaError::InvalidInput(_))
    ));
}

#[test]
fn map_rect_to_source_clamps_extreme_inputs_and_roundtrips_original_boxes() {
    let src = solid_image(159, 119, [0, 0, 0, 255]);
    let prep = preprocess_ocr_image(&src, 2600).unwrap();

    let extreme_rects = [
        // Completely inside padding.
        OcrRect {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        },
        // Negative origin.
        OcrRect {
            x: -500.0,
            y: -500.0,
            width: 20.0,
            height: 20.0,
        },
        // Straddling origin with negative size.
        OcrRect {
            x: -30.0,
            y: -30.0,
            width: 10.0,
            height: 10.0,
        },
        // Far out of bounds.
        OcrRect {
            x: 100_000.0,
            y: 100_000.0,
            width: 50_000.0,
            height: 50_000.0,
        },
        // Negative width/height must still yield non-negative extents.
        OcrRect {
            x: 100.0,
            y: 100.0,
            width: -80.0,
            height: -40.0,
        },
        // NaN / Inf fields.
        OcrRect {
            x: f32::NAN,
            y: f32::INFINITY,
            width: f32::NEG_INFINITY,
            height: f32::NAN,
        },
        OcrRect {
            x: f32::INFINITY,
            y: f32::NEG_INFINITY,
            width: f32::INFINITY,
            height: f32::INFINITY,
        },
    ];
    for rect in extreme_rects {
        assert_rect_in_bounds(&prep.map_rect_to_source(rect), src.width, src.height);
    }

    // Roundtrip: original boxes -> prepared coordinates -> map_rect_to_source.
    for (x, y, w, h) in [
        (0.0f32, 0.0f32, 10.0f32, 5.0f32),
        (12.0, 8.0, 50.0, 40.0),
        (100.0, 80.0, 59.0, 39.0),
    ] {
        let in_prepared = OcrRect {
            x: x * prep.scale + prep.pad_x as f32,
            y: y * prep.scale + prep.pad_y as f32,
            width: w * prep.scale,
            height: h * prep.scale,
        };
        let mapped = prep.map_rect_to_source(in_prepared);
        assert!(
            (mapped.x - x).abs() <= 1.0,
            "x roundtrip: {mapped:?} vs {x}"
        );
        assert!(
            (mapped.y - y).abs() <= 1.0,
            "y roundtrip: {mapped:?} vs {y}"
        );
        assert!(
            (mapped.width - w).abs() <= 1.0,
            "w roundtrip: {mapped:?} vs {w}"
        );
        assert!(
            (mapped.height - h).abs() <= 1.0,
            "h roundtrip: {mapped:?} vs {h}"
        );
    }

    // Downsampled large image roundtrip too.
    let big = solid_image(4000, 2000, [0; 4]);
    let big_prep = preprocess_ocr_image(&big, 2600).unwrap();
    let orig = OcrRect {
        x: 400.0,
        y: 200.0,
        width: 800.0,
        height: 600.0,
    };
    let forward = OcrRect {
        x: orig.x * big_prep.scale,
        y: orig.y * big_prep.scale,
        width: orig.width * big_prep.scale,
        height: orig.height * big_prep.scale,
    };
    let back = big_prep.map_rect_to_source(forward);
    assert!((back.x - orig.x).abs() <= 1.0);
    assert!((back.y - orig.y).abs() <= 1.0);
    assert!((back.width - orig.width).abs() <= 1.0);
    assert!((back.height - orig.height).abs() <= 1.0);
}

#[test]
fn clean_winrt_line_words_handles_chinese_punctuation_and_latin() {
    assert_eq!(
        clean_winrt_line_words(&["你", "好", "世", "界"]),
        "你好世界"
    );
    assert_eq!(
        clean_winrt_line_words(&["你好", "，", "世界", "！"]),
        "你好，世界！"
    );
    assert_eq!(clean_winrt_line_words(&["（", "测试", "）"]), "（测试）");
    assert_eq!(
        clean_winrt_line_words(&["中国", "。", "北京", "：", "天安门"]),
        "中国。北京：天安门"
    );

    assert_eq!(
        clean_winrt_line_words(&["Hello", "World", "2026"]),
        "Hello World 2026"
    );

    // Mixed CJK and Latin transitions insert one half-width space deterministically.
    assert_eq!(
        clean_winrt_line_words(&["你好", "World", "你好"]),
        "你好 World 你好"
    );
    assert_eq!(
        clean_winrt_line_words(&["版本", "v2", "已发布"]),
        "版本 v2 已发布"
    );

    // Empty and whitespace-only tokens are filtered; surrounding whitespace trimmed.
    assert_eq!(clean_winrt_line_words(&[]), "");
    assert_eq!(clean_winrt_line_words(&["", "   ", "\t", "\n"]), "");
    assert_eq!(
        clean_winrt_line_words(&["  你 ", " ", "好 ", "", " World  ", " 2026"]),
        "你好 World 2026"
    );
}

#[test]
fn clean_winrt_line_words_handles_curly_quotes_and_keeps_english_spaces() {
    assert_eq!(clean_winrt_line_words(&["“", "你好", "”"]), "“你好”");
    assert_eq!(clean_winrt_line_words(&["‘", "引用", "’"]), "‘引用’");
    assert_eq!(
        clean_winrt_line_words(&["他说", "：“", "你好", "”", "，", "再见"]),
        "他说：“你好”，再见"
    );
    assert_eq!(
        clean_winrt_line_words(&["“", "你好", "”，", "“", "世界", "”", "。"]),
        "“你好”，“世界”。"
    );
    // English side must keep a half-width space between Latin tokens and CJK/quoted segments.
    assert_eq!(
        clean_winrt_line_words(&["Hello", "“", "你好", "”", "World"]),
        "Hello “你好” World"
    );
    // Curly quote around Latin keeps space on the Latin side while joining adjacent CJK outside.
    assert_eq!(
        clean_winrt_line_words(&["“", "Hello", "”", "你好"]),
        "“ Hello ”你好"
    );
}

#[cfg(target_os = "windows")]
mod winrt_tests {
    use std::process::Stdio;
    use std::ptr;
    use std::time::{Duration, Instant};

    use nianova_ext_sdk::OcrImage;
    use nianova_platform::{PlatformSystemOcr, SystemOcrBackend};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateFontW,
        DEFAULT_CHARSET, DEFAULT_QUALITY, DIB_RGB_COLORS, DeleteDC, DeleteObject, FW_BOLD,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
    };
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
    };

    const CHILD_CASE_ENV: &str = "NIANOVA_WINRT_TEST_CASE";
    const DRIVER_TEST: &str = "winrt_tests::subprocess_driver";

    /// Runs each WinRT case in an isolated child process so COM apartment lifecycle state and
    /// native crashes (STATUS_ACCESS_VIOLATION) cannot cross-contaminate sibling tests.
    fn run_case_in_child(case: &str) {
        let exe = std::env::current_exe().expect("current test exe");
        let mut child = std::process::Command::new(exe)
            .args([DRIVER_TEST, "--exact", "--nocapture"])
            .env(CHILD_CASE_ENV, case)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child test process");

        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            match child.try_wait().expect("query child status") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("WinRT case '{case}' timed out (deadlock) after 60s and was killed");
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let output = child.wait_with_output().expect("collect child output");
        assert!(
            status.success(),
            "WinRT case '{case}' failed with status {status} (0xc0000005 = STATUS_ACCESS_VIOLATION)\n--- stdout ---\n{}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// Single entry point executed in child processes; no-op in normal parent runs.
    #[test]
    fn subprocess_driver() {
        let Ok(case) = std::env::var(CHILD_CASE_ENV) else {
            return;
        };
        match case.as_str() {
            "languages_auto" => case_languages_auto(),
            "mta_blank_and_invalid" => case_mta_blank_and_invalid(),
            "sta_changed_mode" => case_sta_changed_mode(),
            "rendered_ascii" => case_rendered_ascii(),
            "sequential_langs_then_recognize" => case_sequential_langs_then_recognize(),
            "alternating_same_thread" => case_alternating_same_thread(),
            "alternating_cross_thread" => case_alternating_cross_thread(),
            "sta_interleaved_calls" => case_sta_interleaved_calls(),
            other => panic!("unknown WinRT test case: {other}"),
        }
    }

    #[test]
    fn available_languages_starts_with_auto_when_installed() {
        run_case_in_child("languages_auto");
    }

    #[test]
    fn mta_background_thread_blank_and_invalid_language_recognition() {
        run_case_in_child("mta_blank_and_invalid");
    }

    #[test]
    fn sta_initialized_thread_recognize_handles_changed_mode() {
        run_case_in_child("sta_changed_mode");
    }

    #[test]
    fn recognize_rendered_ascii_text_on_mta_thread() {
        run_case_in_child("rendered_ascii");
    }

    #[test]
    fn sequential_available_languages_then_recognize_does_not_crash() {
        run_case_in_child("sequential_langs_then_recognize");
    }

    #[test]
    fn alternating_languages_and_recognize_same_thread_no_crash() {
        run_case_in_child("alternating_same_thread");
    }

    #[test]
    fn alternating_languages_and_recognize_cross_thread_no_crash() {
        run_case_in_child("alternating_cross_thread");
    }

    #[test]
    fn sta_preinitialized_thread_interleaved_with_mta_calls_no_crash() {
        run_case_in_child("sta_interleaved_calls");
    }

    fn case_languages_auto() {
        let langs = PlatformSystemOcr.available_languages();
        if !langs.is_empty() {
            assert_eq!(langs[0].tag, "auto");
            assert!(!langs[0].display_name.is_empty());
            for lang in &langs[1..] {
                assert!(!lang.tag.trim().is_empty());
                assert_ne!(lang.tag, "auto");
            }
        }
    }

    fn case_mta_blank_and_invalid() {
        // Enumerate languages on main thread is NOT called first here; query inside worker via WinRT
        // after recognize so MTA teardown order is isolated.
        let handle = std::thread::spawn(|| {
            let backend = PlatformSystemOcr;
            unsafe {
                let hr = CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32);
                let own_com = hr == 0 || hr == 1; // S_OK or S_FALSE
                assert!(hr >= 0, "CoInitializeEx MTA failed: {hr:#x}");

                let langs = backend.available_languages();
                if !langs.is_empty() {
                    let white = OcrImage::new(320, 240, vec![255u8; 320 * 240 * 4]).unwrap();
                    let result = backend
                        .recognize(&white, None)
                        .expect("blank white image should succeed with system OCR");
                    assert_eq!(result.engine_id, "system");
                    assert!(
                        result.text.trim().is_empty(),
                        "expected no text on blank white image, got {:?}",
                        result.text
                    );
                    assert!(result.lines.is_empty());
                }

                // Invalid / uninstalled language tag must return a clear Chinese error.
                let tiny = OcrImage::new(64, 64, vec![255u8; 64 * 64 * 4]).unwrap();
                let err = backend
                    .recognize(&tiny, Some("zz-Invalid"))
                    .expect_err("invalid language tag must fail");
                let msg = err.to_string();
                assert!(
                    msg.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                    "non-Chinese error: {msg}"
                );
                assert!(msg.contains("zz-Invalid"), "error should name tag: {msg}");

                if own_com {
                    CoUninitialize();
                }
            }
        });
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = handle.join();
            let _ = done_tx.send(r);
        });
        done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("MTA recognize worker thread timed out")
            .expect("MTA worker thread panicked");
    }

    fn case_sta_changed_mode() {
        unsafe {
            let hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
            assert!(hr == 0 || hr == 1, "CoInitializeEx STA failed: {hr:#x}");
            let langs = PlatformSystemOcr.available_languages();
            if !langs.is_empty() {
                let white = OcrImage::new(200, 150, vec![255u8; 200 * 150 * 4]).unwrap();
                let result = PlatformSystemOcr
                    .recognize(&white, Some("auto"))
                    .expect("recognize on STA thread via RPC_E_CHANGED_MODE path");
                assert_eq!(result.engine_id, "system");
            }
            CoUninitialize();
        }
    }

    /// Renders crisp black ASCII text on a white background via GDI and returns RGBA bytes.
    fn render_text_rgba(text: &str, width: u32, height: u32) -> Vec<u8> {
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            assert!(!dc.is_null(), "CreateCompatibleDC failed");
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = width as i32;
            bmi.bmiHeader.biHeight = -(height as i32); // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut core::ffi::c_void = ptr::null_mut();
            let hbmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            assert!(
                !hbmp.is_null() && !bits.is_null(),
                "CreateDIBSection failed"
            );
            let old_bmp = SelectObject(dc, hbmp);

            std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize)
                .fill(255);

            let face: Vec<u16> = "Arial".encode_utf16().chain(std::iter::once(0)).collect();
            let font = CreateFontW(
                72,
                0,
                0,
                0,
                FW_BOLD as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                DEFAULT_QUALITY as u32,
                0,
                face.as_ptr(),
            );
            assert!(!font.is_null(), "CreateFontW failed");
            let old_font = SelectObject(dc, font);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00000000); // black

            let wide: Vec<u16> = text.encode_utf16().collect();
            let ok = TextOutW(dc, 24, 24, wide.as_ptr(), wide.len() as i32);
            assert_ne!(ok, 0, "TextOutW failed");

            let bgra = std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize);
            let mut rgba = Vec::with_capacity(bgra.len());
            let (pixels, _rem) = bgra.as_chunks::<4>();
            for px in pixels {
                rgba.push(px[0]);
                rgba.push(px[0]);
                rgba.push(px[0]);
                rgba.push(255);
            }

            SelectObject(dc, old_font);
            SelectObject(dc, old_bmp);
            DeleteObject(font);
            DeleteObject(hbmp);
            DeleteDC(dc);
            rgba
        }
    }

    fn case_rendered_ascii() {
        let result = std::thread::spawn(|| {
            let langs = PlatformSystemOcr.available_languages();
            if !langs.is_empty() {
                let rgba = render_text_rgba("HELLO WORLD 2026", 900, 160);
                let image = OcrImage::new(900, 160, rgba).unwrap();
                let result = PlatformSystemOcr
                    .recognize(&image, None)
                    .expect("OCR of crisp rendered ASCII text should succeed");
                let normalized: String = result
                    .text
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .collect::<String>()
                    .to_uppercase();
                assert!(
                    normalized.contains("HELLO") && normalized.contains("WORLD"),
                    "expected rendered words in OCR output, got text={:?}",
                    result.text
                );
                for line in &result.lines {
                    assert!(line.bounds.width >= 0.0 && line.bounds.height >= 0.0);
                    assert!(line.bounds.x >= 0.0 && line.bounds.x + line.bounds.width <= 901.0);
                    assert!(line.bounds.y >= 0.0 && line.bounds.y + line.bounds.height <= 161.0);
                    for word in &line.words {
                        assert!(word.bounds.width >= 0.0 && word.bounds.x >= 0.0);
                        assert!(word.bounds.x + word.bounds.width <= 901.0);
                    }
                }
            }
        })
        .join();
        result.expect("rendered ASCII OCR worker thread panicked");
    }

    /// Acceptance-critical flow: list engines (queries available_languages) then recognize.
    fn case_sequential_langs_then_recognize() {
        let langs = PlatformSystemOcr.available_languages();
        let has_langs = !langs.is_empty();
        let worker = std::thread::spawn(move || {
            let _ = PlatformSystemOcr.available_languages();
            if has_langs {
                let white = OcrImage::new(320, 240, vec![255u8; 320 * 240 * 4]).unwrap();
                PlatformSystemOcr
                    .recognize(&white, None)
                    .expect("recognize after available_languages must succeed without crashing");
            }
        });
        worker.join().expect("worker thread join");
    }

    fn assert_blank_recognizes(backend: &PlatformSystemOcr, round: usize, ctx: &str) {
        let white = OcrImage::new(200, 120, vec![255u8; 200 * 120 * 4]).unwrap();
        let res = backend
            .recognize(&white, None)
            .unwrap_or_else(|e| panic!("{ctx} round {round} recognize failed: {e}"));
        assert_eq!(res.engine_id, "system");
        assert!(
            res.text.trim().is_empty(),
            "{ctx} round {round} text={:?}",
            res.text
        );
    }

    fn case_alternating_same_thread() {
        // No outer CoInitializeEx held: exercises ComInitGuard full init/uninit balance each call.
        std::thread::spawn(|| {
            let backend = PlatformSystemOcr;
            for round in 0..6 {
                let langs = backend.available_languages();
                if !langs.is_empty() {
                    assert_eq!(langs[0].tag, "auto");
                    assert_blank_recognizes(&backend, round, "same-thread");
                    assert!(!backend.available_languages().is_empty());
                }
            }
        })
        .join()
        .expect("same-thread alternating worker panicked");
    }

    fn case_alternating_cross_thread() {
        // Strict ping-pong between two threads with no overlapping COM init on the same apartment
        // stack, so per-round MTA teardown would trigger if MTA wasn't pinned process-wide.
        let (tx_a, rx_a) = std::sync::mpsc::channel::<usize>();
        let (tx_b, rx_b) = std::sync::mpsc::channel::<usize>();

        let worker_b = std::thread::spawn(move || {
            let backend = PlatformSystemOcr;
            while let Ok(round) = rx_b.recv() {
                if !backend.available_languages().is_empty() {
                    assert_blank_recognizes(&backend, round, "thread-B-recognize");
                    assert!(!backend.available_languages().is_empty());
                }
                tx_a.send(round).unwrap();
            }
        });

        let backend = PlatformSystemOcr;
        for round in 0..6 {
            let _ = backend.available_languages();
            tx_b.send(round).unwrap();
            rx_a.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        drop(tx_b);
        worker_b.join().expect("thread B panicked");
    }

    fn case_sta_interleaved_calls() {
        // STA thread does interleaved calls while MTA worker threads call concurrently.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mta_stop = std::sync::Arc::clone(&stop);
        let mta_workers: Vec<_> = (0..2)
            .map(|_| {
                let mta_stop = std::sync::Arc::clone(&mta_stop);
                std::thread::spawn(move || {
                    let backend = PlatformSystemOcr;
                    let mut n = 0usize;
                    let has_langs = !backend.available_languages().is_empty();
                    while !mta_stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = backend.available_languages();
                        if has_langs {
                            assert_blank_recognizes(&backend, n, "concurrent-mta");
                        }
                        n += 1;
                    }
                })
            })
            .collect();

        let sta_result = std::thread::spawn(move || unsafe {
            let hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
            assert!(hr == 0 || hr == 1, "STA CoInitializeEx failed: {hr:#x}");
            let backend = PlatformSystemOcr;
            for round in 0..5 {
                let langs = backend.available_languages();
                if !langs.is_empty() {
                    assert_blank_recognizes(&backend, round, "sta-thread");
                }
            }
            CoUninitialize();
        })
        .join();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for w in mta_workers {
            w.join().expect("MTA concurrent worker panicked");
        }
        sta_result.expect("STA thread panicked");
    }
}

#[cfg(target_os = "windows")]
mod filter_zh_en_tests {
    use nianova_ext_sdk::OcrLanguageInfo;
    use nianova_platform::windows::ocr::filter_zh_en_languages;

    fn langs(tags: &[&str]) -> Vec<OcrLanguageInfo> {
        tags.iter()
            .map(|tag| OcrLanguageInfo {
                tag: (*tag).to_owned(),
                display_name: format!("Display {tag}"),
            })
            .collect()
    }

    fn tags(list: &[OcrLanguageInfo]) -> Vec<&str> {
        list.iter().map(|l| l.tag.as_str()).collect()
    }

    #[test]
    fn mixed_case_prefixes_match_and_preserve_original_tags() {
        let filtered = filter_zh_en_languages(langs(&["ZH-Hans", "EN-us"]));
        assert_eq!(tags(&filtered), vec!["ZH-Hans", "EN-us"]);
        assert_eq!(filtered[0].display_name, "Display ZH-Hans");
        assert_eq!(filtered[1].display_name, "Display EN-us");
    }

    #[test]
    fn zh_first_en_second_stable_within_family_and_other_languages_filtered() {
        let filtered = filter_zh_en_languages(langs(&[
            "en-US",
            "ja-JP",
            "zh-Hant-TW",
            "ko-KR",
            "zh-Hans-CN",
            "ru-RU",
            "en-GB",
            "fr-FR",
        ]));
        assert_eq!(
            tags(&filtered),
            vec!["zh-Hant-TW", "zh-Hans-CN", "en-US", "en-GB"]
        );

        // Only English installed -> English packs returned without Chinese.
        let en_only = filter_zh_en_languages(langs(&["ja-JP", "en-GB", "en-US"]));
        assert_eq!(tags(&en_only), vec!["en-GB", "en-US"]);

        // Bare 2-char prefixes also match zh* / en*.
        let bare = filter_zh_en_languages(langs(&["en", "zh"]));
        assert_eq!(tags(&bare), vec!["zh", "en"]);
    }

    #[test]
    fn all_non_zh_en_or_empty_falls_back_to_original_list_unchanged() {
        let original = langs(&["ja-JP", "ko-KR", "fr-FR", "de-DE"]);
        assert_eq!(filter_zh_en_languages(original.clone()), original);
        assert!(filter_zh_en_languages(Vec::new()).is_empty());
    }

    #[test]
    fn non_ascii_multibyte_and_single_char_tags_never_panic() {
        let input = langs(&[
            "",
            "z",
            "e",
            "é",
            "中",
            "中文字",
            "中文测试",
            "😀",
            "😀😀",
            "é😀x",
            "a😀",
            "z中",
            "e英",
            "zh-CN",
            "EN",
        ]);
        let filtered = filter_zh_en_languages(input);
        assert_eq!(tags(&filtered), vec!["zh-CN", "EN"]);
    }
}
