//! Live end-to-end tests against the real portable `ppocr-v6-tiny` ONNX model, ONNX Runtime 1.24.4
//! DLL, and Windows WinRT system OCR, using Win32 GDI-rendered Microsoft YaHei text.
//!
//! READ-ONLY on the portable user directory: `models_dir` and `runtime_dir` point directly at the
//! portable data directory, `temp_dir` points at a private `TempDir`, and `delete_model` /
//! `start_model_download` are never invoked. A file (size, mtime) snapshot is asserted unchanged.

mod imp {
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::Mutex;
    use std::time::{Duration, Instant, SystemTime};

    use nianova_ext_sdk::{
        HostOcr, OCR_ENGINE_PPOCR_V6_TINY, OCR_ENGINE_SYSTEM, OcrEngineStatus, OcrImage, OcrRequest,
    };
    use nianova_ocr::{OcrManager, OcrStorageDirs, ort_runtime_initialized};

    /// Serialize real-model tests so ONNX cold-load timing and ORT global init do not race.
    static REAL_OCR_LOCK: Mutex<()> = Mutex::new(());

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        header: BitmapInfoHeader,
        colors: [u32; 3],
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        fn CreateDIBSection(
            hdc: *mut c_void,
            pbmi: *const BitmapInfo,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            hsection: *mut c_void,
            offset: u32,
        ) -> *mut c_void;
        fn CreateFontW(
            c_height: i32,
            c_width: i32,
            c_escapement: i32,
            c_orientation: i32,
            c_weight: i32,
            b_italic: i32,
            b_underline: i32,
            b_strike_out: i32,
            i_char_set: u32,
            i_out_precision: u32,
            i_clip_precision: u32,
            i_quality: u32,
            i_pitch_and_family: u32,
            psz_face_name: *const u16,
        ) -> *mut c_void;
        fn SelectObject(dc: *mut c_void, obj: *mut c_void) -> *mut c_void;
        fn SetBkMode(dc: *mut c_void, mode: i32) -> i32;
        fn SetTextColor(dc: *mut c_void, color: u32) -> u32;
        fn TextOutW(dc: *mut c_void, x: i32, y: i32, text: *const u16, count: i32) -> i32;
        fn DeleteObject(obj: *mut c_void) -> i32;
        fn DeleteDC(dc: *mut c_void) -> i32;
    }

    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;
    const TRANSPARENT: i32 = 1;
    const FW_BOLD: i32 = 700;
    const DEFAULT_CHARSET: u32 = 1;
    const ANTIALIASED_QUALITY: u32 = 4;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "nianova-real-ocr-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create isolated temp root");
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn portable_data_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("dist/nianova-0.4.0-x64-portable/nianova-data/data")
    }

    /// Returns `(models_dir, runtime_dir)` if and only if the real model + runtime files exist.
    fn real_model_dirs(test_name: &str) -> Option<(PathBuf, PathBuf)> {
        let data = portable_data_dir();
        let models_dir = data.join("ocr-models");
        let runtime_dir = data.join("ocr-runtime");
        let model_ok = [
            "ppocr-v6-tiny/manifest.json",
            "ppocr-v6-tiny/det/inference.onnx",
            "ppocr-v6-tiny/det/inference.yml",
            "ppocr-v6-tiny/rec/inference.onnx",
            "ppocr-v6-tiny/rec/inference.yml",
        ]
        .iter()
        .all(|rel| models_dir.join(rel).is_file());
        let runtime_ok = [
            "onnxruntime/1.24.4/onnxruntime.dll",
            "onnxruntime/1.24.4/runtime-manifest.json",
        ]
        .iter()
        .all(|rel| runtime_dir.join(rel).is_file());
        if model_ok && runtime_ok {
            Some((models_dir, runtime_dir))
        } else {
            println!(
                "SKIP {test_name}: real models/runtime not found under {}",
                data.display()
            );
            None
        }
    }

    fn snapshot_tree(root: &Path) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                let meta = fs::metadata(&path).unwrap();
                if meta.is_dir() {
                    stack.push(path);
                } else {
                    out.push((path, meta.len(), meta.modified().ok()));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Renders multi-line text with Microsoft YaHei onto a white RGBA canvas via Win32 GDI.
    fn render_lines_rgba(
        lines: &[(&str, i32, i32)],
        font_px: i32,
        width: u32,
        height: u32,
    ) -> OcrImage {
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            assert!(!dc.is_null(), "CreateCompatibleDC failed");
            let bmi = BitmapInfo {
                header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: width as i32,
                    bi_height: -(height as i32), // top-down DIB
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                colors: [0; 3],
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let hbmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            assert!(
                !hbmp.is_null() && !bits.is_null(),
                "CreateDIBSection failed"
            );
            let old_bmp = SelectObject(dc, hbmp);

            std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize)
                .fill(255);

            let face: Vec<u16> = "Microsoft YaHei"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let font = CreateFontW(
                font_px,
                0,
                0,
                0,
                FW_BOLD,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                0,
                0,
                ANTIALIASED_QUALITY,
                0,
                face.as_ptr(),
            );
            assert!(!font.is_null(), "CreateFontW failed");
            let old_font = SelectObject(dc, font);
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, 0x00000000); // pure black

            for (text, x, y) in lines {
                let wide: Vec<u16> = text.encode_utf16().collect();
                assert_ne!(
                    TextOutW(dc, *x, *y, wide.as_ptr(), wide.len() as i32),
                    0,
                    "TextOutW failed"
                );
            }

            let bgra = std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize);
            let mut rgba = Vec::with_capacity(bgra.len());
            for px in bgra.as_chunks::<4>().0 {
                rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }

            SelectObject(dc, old_font);
            SelectObject(dc, old_bmp);
            DeleteObject(font);
            DeleteObject(hbmp);
            DeleteDC(dc);
            OcrImage::new(width, height, rgba).unwrap()
        }
    }

    fn ink_bounds(img: &OcrImage) -> (u32, u32, u32, u32) {
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (img.width, img.height, 0u32, 0u32);
        for y in 0..img.height {
            for x in 0..img.width {
                if img.rgba[((y * img.width + x) * 4) as usize] < 180 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(min_x <= max_x && min_y <= max_y, "no text ink rendered");
        (min_x, min_y, max_x, max_y)
    }

    fn crop_rgba(img: &OcrImage, x0: u32, y0: u32, x1: u32, y1: u32) -> OcrImage {
        let (w, h) = (x1 - x0, y1 - y0);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in y0..y1 {
            let start = ((y * img.width + x0) * 4) as usize;
            rgba.extend_from_slice(&img.rgba[start..start + (w * 4) as usize]);
        }
        OcrImage::new(w, h, rgba).unwrap()
    }

    /// Image A: normal multi-line mixed CN/EN screenshot at 40px font with generous margins.
    fn image_a() -> OcrImage {
        render_lines_rgba(
            &[("你好世界 Nianova", 24, 20), ("OCR 测试 2026", 24, 88)],
            40,
            660,
            168,
        )
    }

    /// Image B: tight single-line crop, exact 2px white margin top/bottom (4px left/right), 44px font.
    fn image_b() -> OcrImage {
        let canvas = render_lines_rgba(&[("截图识别测试", 40, 20)], 44, 420, 110);
        let (min_x, min_y, max_x, max_y) = ink_bounds(&canvas);
        let cropped = crop_rgba(
            &canvas,
            min_x.saturating_sub(4),
            min_y.saturating_sub(2), // canvas drawn at y=20 so min_y >= 2 always
            (max_x + 5).min(canvas.width),
            (max_y + 3).min(canvas.height),
        );
        // Verify exact 2px pure-white border on top and bottom rows.
        for x in 0..cropped.width {
            for y in [0u32, 1, cropped.height - 2, cropped.height - 1] {
                let idx = ((y * cropped.width + x) * 4) as usize;
                assert_eq!(
                    &cropped.rgba[idx..idx + 4],
                    &[255, 255, 255, 255],
                    "top/bottom 2px border must be pure white"
                );
            }
        }
        cropped
    }

    fn make_manager(models_dir: &Path, runtime_dir: &Path, tag: &str) -> (TempRoot, OcrManager) {
        let temp = TempRoot::new(tag);
        let mgr = OcrManager::with_platform_system(OcrStorageDirs {
            models_dir: models_dir.to_path_buf(),
            runtime_dir: runtime_dir.to_path_buf(),
            temp_dir: temp.0.join("ocr-tmp"),
        });
        (temp, mgr)
    }

    fn recognize(
        mgr: &OcrManager,
        engine_id: &str,
        label: &str,
        img: &OcrImage,
    ) -> (String, u64, Duration) {
        let started = Instant::now();
        let res = mgr
            .recognize(OcrRequest {
                image: img.clone(),
                engine_id: Some(engine_id.to_owned()),
                language: Some("auto".to_owned()),
            })
            .unwrap_or_else(|e| panic!("[{engine_id}] {label} recognize failed: {e}"));
        let wall = started.elapsed();
        assert_eq!(res.engine_id, engine_id);
        let lines: Vec<&str> = res.lines.iter().map(|l| l.text.as_str()).collect();
        println!(
            "[{engine_id}] {label} ({}x{}): wall={:.1} ms, elapsed_ms={} ms, text={:?}, lines={:?}",
            img.width,
            img.height,
            wall.as_secs_f64() * 1000.0,
            res.elapsed_ms,
            res.text,
            lines
        );
        (res.text, res.elapsed_ms, wall)
    }

    fn assert_contains_all(text: &str, needles: &[&str], ctx: &str) {
        let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        for needle in needles {
            assert!(
                text.contains(needle) || compact.contains(needle),
                "{ctx}: expected output to contain {needle:?}, actual text={text:?}"
            );
        }
    }

    fn assert_engines_ready(mgr: &OcrManager) {
        let engines = mgr.list_engines();
        for id in [OCR_ENGINE_SYSTEM, OCR_ENGINE_PPOCR_V6_TINY] {
            let info = engines
                .iter()
                .find(|e| e.id == id)
                .unwrap_or_else(|| panic!("engine {id} missing from list_engines: {engines:?}"));
            assert_eq!(
                info.status,
                OcrEngineStatus::Ready,
                "engine {id} must be Ready on real portable data, info={info:?}"
            );
        }
    }

    pub(super) fn dual_engine_e2e() {
        let _guard = REAL_OCR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((models_dir, runtime_dir)) =
            real_model_dirs("real_dual_engine_e2e_and_hot_session_reuse")
        else {
            return;
        };

        let snap_before = snapshot_tree(&models_dir);
        let snap_rt_before = snapshot_tree(&runtime_dir);

        let (img_a, img_b) = (image_a(), image_b());
        println!(
            "Rendered image A: {}x{}, image B (tight 2px top/bottom border): {}x{}",
            img_a.width, img_a.height, img_b.width, img_b.height
        );
        assert!(
            img_b.height <= 44,
            "image B should be ~40px tall, got {}",
            img_b.height
        );

        let (_temp, mgr) = make_manager(&models_dir, &runtime_dir, "e2e");

        // 1) Both engines must be Ready on the real on-disk model + runtime.
        let ort_before_list = ort_runtime_initialized();
        assert_engines_ready(&mgr);
        assert_eq!(
            ort_runtime_initialized(),
            ort_before_list,
            "list_engines() must not load onnxruntime.dll early"
        );

        // 2) Windows system native OCR (WinRT) on image A and image B.
        for (img, needles, label) in [
            (&img_a, &["你好", "Nianova", "2026"][..], "WinRT image A"),
            (&img_b, &["截图", "识别"][..], "WinRT image B"),
        ] {
            let (text, _, _) = recognize(&mgr, OCR_ENGINE_SYSTEM, label, img);
            assert_contains_all(&text, needles, label);
        }

        // 3) Local PP-OCRv6-tiny ONNX inference: cold load, warm reuse, tight single line, unload + reload.
        assert!(!mgr.is_session_loaded(), "session should not be loaded yet");
        let ort_init_before = ort_runtime_initialized();
        let (pp_a_cold, _, cold_wall) =
            recognize(&mgr, OCR_ENGINE_PPOCR_V6_TINY, "cold A (first)", &img_a);
        assert!(
            !ort_init_before && ort_runtime_initialized(),
            "onnxruntime.dll must be dynamically loaded on first local inference"
        );
        assert!(
            mgr.is_session_loaded(),
            "session must be resident after inference"
        );
        assert_eq!(
            mgr.loaded_session_engine_id().as_deref(),
            Some(OCR_ENGINE_PPOCR_V6_TINY)
        );
        assert_contains_all(
            &pp_a_cold,
            &["你好", "Nianova", "2026"],
            "PP-OCR cold image A",
        );

        // Consecutive 2nd hot-session call on A: reuse loaded session, much faster than cold session load.
        let (pp_a_hot, _, hot_wall) = recognize(
            &mgr,
            OCR_ENGINE_PPOCR_V6_TINY,
            "hot A (2nd consecutive)",
            &img_a,
        );
        assert_contains_all(
            &pp_a_hot,
            &["你好", "Nianova", "2026"],
            "PP-OCR hot image A",
        );
        println!(
            "PP-OCR cold wall={:.1} ms vs hot wall={:.1} ms (ratio {:.2}x)",
            cold_wall.as_secs_f64() * 1000.0,
            hot_wall.as_secs_f64() * 1000.0,
            cold_wall.as_secs_f64() / hot_wall.as_secs_f64().max(1e-6)
        );
        assert!(
            hot_wall < cold_wall,
            "hot session reuse should be faster than cold load: cold={cold_wall:?} hot={hot_wall:?}"
        );

        // Tight edge-hugging single-line image on PP-OCRv6-tiny (validates 24px det pad + 160px rec pad).
        let (pp_b, _, _) = recognize(&mgr, OCR_ENGINE_PPOCR_V6_TINY, "PP-OCR tight B", &img_b);
        assert_contains_all(&pp_b, &["截图", "识别"], "PP-OCR image B");

        // Manual unload and reload.
        mgr.unload_session();
        assert!(
            !mgr.is_session_loaded(),
            "unload_session() must drop resident session"
        );
        assert!(mgr.loaded_session_engine_id().is_none());
        let (_, _, reload_wall) = recognize(
            &mgr,
            OCR_ENGINE_PPOCR_V6_TINY,
            "reload A after unload",
            &img_a,
        );
        println!(
            "PP-OCR reload-after-unload wall={:.1} ms (should still load cleanly)",
            reload_wall.as_secs_f64() * 1000.0
        );
        assert!(mgr.is_session_loaded());
        let (pp_after_reload, _, _) =
            recognize(&mgr, OCR_ENGINE_PPOCR_V6_TINY, "B after reload", &img_b);
        assert_contains_all(&pp_after_reload, &["截图", "识别"], "PP-OCR after reload B");
        mgr.unload_session();

        // Confirm zero writes to portable model/runtime dirs.
        assert_eq!(
            snapshot_tree(&models_dir),
            snap_before,
            "portable models_dir must remain untouched (size + mtime)"
        );
        assert_eq!(
            snapshot_tree(&runtime_dir),
            snap_rt_before,
            "portable runtime_dir must remain untouched (size + mtime)"
        );
        println!("REAL_DUAL_ENGINE_E2E: ALL ASSERTIONS PASSED (real inference branch executed)");
    }

    pub(super) fn list_engines_bench() {
        let _guard = REAL_OCR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((models_dir, runtime_dir)) =
            real_model_dirs("real_list_engines_500x_performance_bench")
        else {
            return;
        };

        let (_temp, mgr) = make_manager(&models_dir, &runtime_dir, "bench");
        assert_engines_ready(&mgr); // exactly one warmup call before timing

        let start = Instant::now();
        for _ in 0..500 {
            let engines = mgr.list_engines();
            std::hint::black_box(&engines);
            assert!(
                engines
                    .iter()
                    .any(|e| e.id == OCR_ENGINE_PPOCR_V6_TINY && e.status == OcrEngineStatus::Ready)
            );
        }
        let total = start.elapsed();
        println!(
            "BENCH list_engines() x500 on real runtime ({models_dir:?}): total={:.3} ms, avg={:.2} µs/call",
            total.as_secs_f64() * 1000.0,
            total.as_secs_f64() * 1_000_000.0 / 500.0
        );
        assert!(
            total < Duration::from_millis(150),
            "500x list_engines() must finish in <150 ms, took {:.3} ms",
            total.as_secs_f64() * 1000.0
        );
        println!("LIST_ENGINES_500_BENCH: PASSED");
    }
}

#[test]
fn real_dual_engine_e2e_and_hot_session_reuse() {
    imp::dual_engine_e2e();
}

#[test]
fn real_list_engines_500x_performance_bench() {
    imp::list_engines_bench();
}
