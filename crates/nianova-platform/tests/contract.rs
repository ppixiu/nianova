//! Public platform contracts with synthetic inputs and isolated fixtures.

mod discovery {
    use std::path::{Path, PathBuf};

    use nianova_ext_sdk::{FileCategory, FileEntry};
    use nianova_platform::{
        AppDiscoveryBatch, AppDiscoverySource, AppLaunchTarget, BuiltinAppScope, DiscoveredApp,
        DiscoveredAppTarget, merge_app_discovery,
    };

    fn file_entry(path: &str, name: &str, ext: &str) -> FileEntry {
        FileEntry {
            id: 1,
            name: name.to_owned(),
            path: path.to_owned(),
            parent_dir: Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            extension: ext.to_owned(),
            category: FileCategory::from_extension(ext, false),
            size_bytes: 128,
            modified_ts: 1_700_000_000,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    fn launch_target(exe: &str, args: Option<&str>) -> Option<AppLaunchTarget> {
        Some(AppLaunchTarget {
            path: PathBuf::from(exe),
            resolved_path: None,
            activity_ts: 0,
            arguments: args.map(str::to_owned),
            size_bytes: 128,
            is_hidden: false,
            is_system: false,
        })
    }

    fn file_app(path: &str, name: &str, ext: &str, scope: BuiltinAppScope) -> DiscoveredApp {
        let p = PathBuf::from(path);
        let root = p
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(r"C:\"));
        let target = if ext.eq_ignore_ascii_case("exe") {
            launch_target(path, Some(""))
        } else {
            None
        };
        DiscoveredApp {
            target: DiscoveredAppTarget::File(file_entry(path, name, ext)),
            scope,
            root,
            launch_target: target,
            activity_ts: 0,
        }
    }

    fn lnk_app(lnk_path: &str, root: &str, target_exe: &str, args: Option<&str>) -> DiscoveredApp {
        DiscoveredApp {
            target: DiscoveredAppTarget::File(file_entry(
                lnk_path,
                Path::new(lnk_path).file_stem().unwrap().to_str().unwrap(),
                "lnk",
            )),
            scope: BuiltinAppScope::InstalledApps,
            root: PathBuf::from(root),
            launch_target: launch_target(target_exe, args),
            activity_ts: 0,
        }
    }

    fn shell_app(
        aumid: &str,
        display_name: &str,
        root: &str,
        target: Option<(&str, Option<&str>)>,
    ) -> DiscoveredApp {
        DiscoveredApp {
            target: DiscoveredAppTarget::Shell {
                aumid: aumid.to_owned(),
                display_name: display_name.to_owned(),
            },
            scope: BuiltinAppScope::InstalledApps,
            root: PathBuf::from(root),
            launch_target: target.and_then(|(exe, args)| launch_target(exe, args)),
            activity_ts: 0,
        }
    }

    fn batch(source: AppDiscoverySource, entries: Vec<DiscoveredApp>) -> AppDiscoveryBatch {
        AppDiscoveryBatch {
            source,
            entries,
            complete: true,
        }
    }

    fn app_keys(apps: &[DiscoveredApp]) -> Vec<String> {
        let mut keys: Vec<String> = apps
            .iter()
            .map(|app| match &app.target {
                DiscoveredAppTarget::File(entry) => entry.path.to_lowercase(),
                DiscoveredAppTarget::Shell { aumid, .. } => {
                    format!("shell:{}", aumid.to_lowercase())
                }
            })
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn win32_shell_with_empty_or_whitespace_args_dedups_against_lnk_and_bare_exe() {
        let exe = r"C:\Tools\App\app.exe";
        for shell_args in [None, Some(""), Some("   "), Some("\t ")] {
            // Shell + bare exe only (bare exe uses "" to match empty-args Shell).
            let bare = file_app(exe, "app", "exe", BuiltinAppScope::InstalledApps);
            let shell = shell_app(
                "Desktop.App",
                "App",
                r"C:\Tools\App",
                Some((exe, shell_args)),
            );
            let merged = merge_app_discovery(&[batch(
                AppDiscoverySource::AppsFolder,
                vec![shell.clone(), bare],
            )]);
            assert_eq!(
                merged.len(),
                1,
                "Shell with args {shell_args:?} should dedup against bare exe"
            );

            // Shell + .lnk with no arguments -> keeps .lnk and drops the Win32 Shell wrapper.
            let lnk = lnk_app(
                r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\App.lnk",
                r"C:\Users\Alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs",
                exe,
                shell_args.map(|_| ""),
            );
            let merged = merge_app_discovery(&[
                batch(AppDiscoverySource::AppsFolder, vec![shell]),
                batch(AppDiscoverySource::StartMenu(PathBuf::from("x")), vec![lnk]),
            ]);
            assert_eq!(
                app_keys(&merged),
                vec![
                    r"c:\users\alice\appdata\roaming\microsoft\windows\start menu\programs\app.lnk"
                        .to_owned()
                ],
                "Shell with args {shell_args:?} should dedup into the .lnk"
            );
        }
    }

    #[test]
    fn win32_shell_with_non_empty_args_keeps_distinct_arg_shortcuts() {
        let exe = r"C:\Tools\App\app.exe";
        let shell = shell_app("Desktop.App", "App", r"C:\Tools\App", Some((exe, Some(""))));
        let profile_a = lnk_app(
            r"C:\Start\ProfileA.lnk",
            r"C:\Start",
            exe,
            Some("--profile=a"),
        );
        let profile_b = lnk_app(
            r"C:\Start\ProfileB.lnk",
            r"C:\Start",
            exe,
            Some("--profile=b"),
        );
        let merged = merge_app_discovery(&[batch(
            AppDiscoverySource::StartMenu(PathBuf::from(r"C:\Start")),
            vec![profile_a.clone(), profile_b.clone(), shell.clone()],
        )]);
        // Distinct --profile args are both kept, and the no-arg Shell is kept too because there is no
        // no-argument shortcut claiming the default launch.
        assert_eq!(merged.len(), 3, "different args must never be merged");

        // Once a no-arg .lnk exists, the no-arg Shell dedups into it while both profile shortcuts survive.
        let default_lnk = lnk_app(r"C:\Start\Default.lnk", r"C:\Start", exe, None);
        let merged_with_default = merge_app_discovery(&[batch(
            AppDiscoverySource::StartMenu(PathBuf::from(r"C:\Start")),
            vec![profile_a, profile_b, default_lnk, shell],
        )]);
        assert_eq!(merged_with_default.len(), 3);
        assert!(merged_with_default.iter().all(|app| app.file().is_some()));
    }

    #[test]
    fn resolved_short_launch_path_merges_with_equivalent_long_spelling() {
        let shortcut = r"Z:\Start\Editor.lnk";
        let mut link = lnk_app(
            shortcut,
            r"Z:\Start",
            r"Z:\Nianova Fixture\APPLIC~1\EDITOR.EXE",
            None,
        );
        // Model the resolved path supplied by discovery without relying on a volume's 8.3 policy.
        link.launch_target.as_mut().unwrap().resolved_path = Some(PathBuf::from(
            r"\\?\z:\NIANOVA FIXTURE\Application Binaries\EDITOR.EXE",
        ));
        let distinct = r"Z:\Nianova Fixture\Application Binaries\Other.exe";
        let apps = merge_app_discovery(&[batch(
            AppDiscoverySource::StartMenu(PathBuf::from(r"Z:\Start")),
            vec![
                link,
                file_app(
                    "z:/nianova fixture/application binaries/editor.exe",
                    "Editor",
                    "exe",
                    BuiltinAppScope::InstalledApps,
                ),
                file_app(distinct, "Other", "exe", BuiltinAppScope::InstalledApps),
            ],
        )]);
        assert_eq!(
            app_keys(&apps),
            [distinct.to_lowercase(), shortcut.to_lowercase()]
        );
    }
}

mod file_ops {
    use std::path::{Path, PathBuf};

    use nianova_ext_sdk::Result;
    use nianova_platform::{FileOpsBackend, PlatformFileOps, ShellLaunchSpec};

    struct MinimalFileOps;
    impl FileOpsBackend for MinimalFileOps {
        fn open_path(&self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn reveal_in_explorer(&self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn move_to_trash(&self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn rename_path(&self, path: &Path, _new_name: &str) -> Result<PathBuf> {
            Ok(path.to_path_buf())
        }
        fn discover_installed_apps(&self) -> Vec<nianova_ext_sdk::FileEntry> {
            Vec::new()
        }
    }

    #[test]
    fn file_ops_backend_default_method_return_values() {
        let ops = MinimalFileOps;
        assert!(ops.open_path_as_admin(Path::new("a.exe")).is_err());
        assert!(
            ops.open_shell_target(&ShellLaunchSpec {
                target: "ms-settings:bluetooth".into(),
                args: None,
                run_as_admin: false,
            })
            .is_err()
        );
        assert!(ops.launch_shell_app("Aumid!App").is_err());
        assert!(ops.discover_apps(&Default::default()).is_empty());
        assert!(ops.discover_installed_browsers().is_empty());
        assert!(
            ops.open_url_with_browser("https://example.com", None)
                .is_err()
        );
        // Trait default for system_tool_exists returns true for minimal stubs.
        assert!(ops.system_tool_exists("anything.exe"));
    }

    #[test]
    fn windows_open_url_rejects_non_http_and_unsafe_urls_without_launching() {
        let ops = PlatformFileOps;
        let bad_urls = [
            "file:///C:/Windows/System32/cmd.exe",
            "file://localhost/c:/Windows/notepad.exe",
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "cmd.exe",
            "cmd.exe /c whoami",
            "powershell.exe",
            "",
            "   ",
            "http://",
            "https://",
            "http:///path-only",
            "https://   ",
            "http://\n",
            "https://example.com/path\nwith-newline",
            "https://exa\0mple.com/",
            "https://example.com/\ttab",
            "mailto:test@example.com",
        ];
        for url in bad_urls {
            for exe in [None, Some(Path::new("cmd.exe"))] {
                let res = ops.open_url_with_browser(url, exe);
                assert!(
                    res.is_err(),
                    "must reject url {url:?} with browser {exe:?}: {res:?}"
                );
            }
        }

        // Non-.exe custom browser executable (even when the file exists) must be rejected before spawn.
        let tmp = tempfile::tempdir().unwrap();
        for name in ["browser.txt", "browser.bat", "browser.cmd"] {
            let p = tmp.path().join(name);
            std::fs::write(&p, b"echo should never run").unwrap();
            assert!(
                ops.open_url_with_browser("https://example.com/", Some(&p))
                    .is_err(),
                "non-.exe browser path must be rejected: {p:?}"
            );
        }

        for missing in [
            PathBuf::from("relative-fixture.exe"),
            tmp.path().join("missing.exe"),
        ] {
            assert!(
                ops.open_url_with_browser("https://example.com/", Some(&missing))
                    .is_err(),
                "missing browser executable must be rejected: {missing:?}"
            );
        }
    }

    #[test]
    fn windows_system_tool_exists_rejects_path_traversal() {
        let ops = PlatformFileOps;
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../cmd.exe",
            r"..\cmd.exe",
            r"..\SysWOW64\cmd.exe",
            r"sub\..\..\cmd.exe",
            r"C:\Windows\System32\cmd.exe",
            "c:/windows/system32/cmd.exe",
            "/Windows/System32/cmd.exe",
            r"\Windows\System32\cmd.exe",
            r"\\server\share\tool.exe",
            r"sub\\cmd.exe",
            "cmd.exe\0",
        ] {
            assert!(
                !ops.system_tool_exists(bad),
                "path traversal/absolute must be rejected: {bad:?}"
            );
        }
    }
}

mod ocr {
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
        let image = solid_image(200, 120, [200, 10, 10, 255]);
        let max_dim = 130;
        let prepared = preprocess_ocr_image(&image, max_dim).unwrap();
        assert_eq!(prepared.width, 130);
        assert_eq!(prepared.height, 78);
        assert_eq!((prepared.pad_x, prepared.pad_y), (0, 0));
        assert!(prepared.width <= max_dim && prepared.height <= max_dim);
        assert_eq!(
            prepared.rgba.len(),
            (prepared.width * prepared.height * 4) as usize
        );
        assert!((prepared.scale - 0.65).abs() < 1e-3);

        // Portrait image at the minimum width for the unpadded branch.
        let tall = solid_image(160, 200, [0, 0, 0, 255]);
        let tall_p = preprocess_ocr_image(&tall, max_dim).unwrap();
        assert_eq!(tall_p.height, 130);
        assert_eq!(tall_p.width, 104);
        assert_eq!((tall_p.pad_x, tall_p.pad_y), (0, 0));
    }

    #[test]
    fn narrow_tall_and_extreme_small_max_dimension_never_overflow_or_panic() {
        let narrow = solid_image(10, 300, [1, 2, 3, 255]);
        let p = preprocess_ocr_image(&narrow, 260).unwrap();
        assert!(p.width >= 1 && p.width <= 260);
        assert!(p.height >= 1 && p.height <= 260);
        assert_eq!(p.rgba.len(), (p.width * p.height * 4) as usize);

        for max_dim in [1u32, 2, 20, 31, 32, 33, 64] {
            for (w, h) in [(1u32, 1u32), (10, 300), (159, 119), (160, 120), (160, 160)] {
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
        let big_prep = preprocess_ocr_image(&solid_image(200, 120, [0; 4]), 130).unwrap();
        let orig = rect(20.0, 12.0, 40.0, 36.0);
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
}

#[test]
fn readonly_mapping_reads_file_contents_and_handles_empty_paths() {
    use nianova_platform::ReadOnlyFileMapping;

    let dir = tempfile::tempdir().unwrap();
    let content = dir.path().join("content.bin");
    std::fs::write(&content, b"mapped bytes").unwrap();
    assert_eq!(
        ReadOnlyFileMapping::open(&content).unwrap().as_bytes(),
        b"mapped bytes"
    );

    let empty = dir.path().join("empty.bin");
    std::fs::write(&empty, b"").unwrap();
    assert!(
        ReadOnlyFileMapping::open(&empty)
            .unwrap()
            .as_bytes()
            .is_empty()
    );
    assert!(ReadOnlyFileMapping::open(&dir.path().join("missing.bin")).is_err());
    assert!(ReadOnlyFileMapping::open(dir.path()).is_err());
}
