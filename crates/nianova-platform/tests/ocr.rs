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

fn rect(x: f32, y: f32, width: f32, height: f32) -> OcrRect {
    OcrRect {
        x,
        y,
        width,
        height,
    }
}

fn assert_rect_near(actual: OcrRect, expected: OcrRect, tol: f32) {
    for (got, want) in [
        (actual.x, expected.x),
        (actual.y, expected.y),
        (actual.width, expected.width),
        (actual.height, expected.height),
    ] {
        assert!((got - want).abs() <= tol, "{actual:?} != {expected:?}");
    }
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
        for (x, y) in [
            (0, 0),
            (prepared.width - 1, 0),
            (0, prepared.height - 1),
            (prepared.width - 1, prepared.height - 1),
        ] {
            assert_eq!(pixel_at(&prepared, x, y), white, "corner ({x}, {y})");
        }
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

    let mapped = prepared.map_rect_to_source(rect(10.0, 20.0, 30.0, 40.0));
    assert_rect_near(mapped, rect(10.0, 20.0, 30.0, 40.0), 1e-3);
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
        rect(0.0, 0.0, 10.0, 10.0),
        // Negative origin.
        rect(-500.0, -500.0, 20.0, 20.0),
        // Straddling origin with negative size.
        rect(-30.0, -30.0, 10.0, 10.0),
        // Far out of bounds.
        rect(100_000.0, 100_000.0, 50_000.0, 50_000.0),
        // Negative width/height must still yield non-negative extents.
        rect(100.0, 100.0, -80.0, -40.0),
        // NaN / Inf fields.
        rect(f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::NAN),
        rect(
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::INFINITY,
            f32::INFINITY,
        ),
    ];
    for rect in extreme_rects {
        assert_rect_in_bounds(&prep.map_rect_to_source(rect), src.width, src.height);
    }

    // Roundtrip: original boxes -> prepared coordinates -> map_rect_to_source.
    for orig in [
        rect(0.0, 0.0, 10.0, 5.0),
        rect(12.0, 8.0, 50.0, 40.0),
        rect(100.0, 80.0, 59.0, 39.0),
    ] {
        let in_prepared = rect(
            orig.x * prep.scale + prep.pad_x as f32,
            orig.y * prep.scale + prep.pad_y as f32,
            orig.width * prep.scale,
            orig.height * prep.scale,
        );
        assert_rect_near(prep.map_rect_to_source(in_prepared), orig, 1.0);
    }

    // Downsampled large image roundtrip too.
    let big_prep = preprocess_ocr_image(&solid_image(4000, 2000, [0; 4]), 2600).unwrap();
    let orig = rect(400.0, 200.0, 800.0, 600.0);
    let forward = rect(
        orig.x * big_prep.scale,
        orig.y * big_prep.scale,
        orig.width * big_prep.scale,
        orig.height * big_prep.scale,
    );
    assert_rect_near(big_prep.map_rect_to_source(forward), orig, 1.0);
}

#[test]
fn clean_winrt_line_words_handles_chinese_punctuation_and_latin() {
    for (words, expected) in [
        (&["你", "好", "世", "界"][..], "你好世界"),
        (&["你好", "，", "世界", "！"][..], "你好，世界！"),
        (&["（", "测试", "）"][..], "（测试）"),
        (
            &["中国", "。", "北京", "：", "天安门"][..],
            "中国。北京：天安门",
        ),
        (&["Hello", "World", "2026"][..], "Hello World 2026"),
        // Mixed CJK and Latin transitions insert one half-width space deterministically.
        (&["你好", "World", "你好"][..], "你好 World 你好"),
        (&["版本", "v2", "已发布"][..], "版本 v2 已发布"),
        // Empty and whitespace-only tokens are filtered; surrounding whitespace trimmed.
        (&[][..], ""),
        (&["", "   ", "\t", "\n"][..], ""),
        (
            &["  你 ", " ", "好 ", "", " World  ", " 2026"][..],
            "你好 World 2026",
        ),
        (&["“", "你好", "”"][..], "“你好”"),
        (&["‘", "引用", "’"][..], "‘引用’"),
        (
            &["他说", "：“", "你好", "”", "，", "再见"][..],
            "他说：“你好”，再见",
        ),
        (
            &["“", "你好", "”，", "“", "世界", "”", "。"][..],
            "“你好”，“世界”。",
        ),
        // English side keeps a half-width space around quoted Latin/CJK segments.
        (
            &["Hello", "“", "你好", "”", "World"][..],
            "Hello “你好” World",
        ),
        (&["“", "Hello", "”", "你好"][..], "“ Hello ”你好"),
    ] {
        assert_eq!(clean_winrt_line_words(words), expected, "words={words:?}");
    }
}

#[test]
fn winrt_language_query_then_recognition_error_does_not_crash() {
    use std::time::{Duration, Instant};

    use nianova_platform::{PlatformSystemOcr, SystemOcrBackend};

    const CHILD: &str = "NIANOVA_TEST_WINRT_CRASH_CHILD";
    const TEST: &str = "winrt_language_query_then_recognition_error_does_not_crash";

    if std::env::var_os(CHILD).is_some() {
        let exercise = || {
            let backend = PlatformSystemOcr;
            let image = solid_image(64, 64, [255; 4]);
            // Always enter the recognition error path, even without any installed OCR language.
            let _ = backend.available_languages();
            let error = backend.recognize(&image, Some("zz-Invalid")).unwrap_err();
            assert!(error.to_string().contains("zz-Invalid"), "{error}");
        };

        exercise();
        std::thread::spawn(exercise).join().unwrap();
        exercise();
    } else {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "WinRT child failed or crashed: {status}");
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("WinRT child did not exit within 30 seconds");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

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

    fn assert_filtered(input: &[&str], expected: &[&str]) {
        assert_eq!(
            tags(&filter_zh_en_languages(langs(input))),
            expected,
            "input={input:?}"
        );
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
        assert_filtered(
            &[
                "en-US",
                "ja-JP",
                "zh-Hant-TW",
                "ko-KR",
                "zh-Hans-CN",
                "ru-RU",
                "en-GB",
                "fr-FR",
            ],
            &["zh-Hant-TW", "zh-Hans-CN", "en-US", "en-GB"],
        );
        // Only English installed -> English packs returned without Chinese.
        assert_filtered(&["ja-JP", "en-GB", "en-US"], &["en-GB", "en-US"]);
        // Bare 2-char prefixes also match zh* / en*.
        assert_filtered(&["en", "zh"], &["zh", "en"]);
    }

    #[test]
    fn all_non_zh_en_or_empty_falls_back_to_original_list_unchanged() {
        let original = langs(&["ja-JP", "ko-KR", "fr-FR", "de-DE"]);
        assert_eq!(filter_zh_en_languages(original.clone()), original);
        assert!(filter_zh_en_languages(Vec::new()).is_empty());
    }

    #[test]
    fn non_ascii_multibyte_and_single_char_tags_never_panic() {
        assert_filtered(
            &[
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
            ],
            &["zh-CN", "EN"],
        );
    }
}
