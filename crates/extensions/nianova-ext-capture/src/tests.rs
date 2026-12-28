use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nianova_core::{CMD_SEARCH_TOGGLE, CoreExtension, EventBus, ExtensionManager};
use nianova_ext_sdk::{
    EXT_API_VERSION, ExtensionHost, ExtensionKind, ExtensionManifest, FileCategory, FileChunkRead,
    FileEntry, FilePrefixRead, HostCapability, HostFileReader, HostOcr, HostScreenCapture,
    HotkeySpec, NianovaError, NianovaExtension, OcrEngineInfo, OcrEngineStatus, OcrImage,
    OcrRequest, OcrResult, OcrStatusSubscription, Permission, Result, ScreenFrame, ScreenMonitor,
    ScreenPoint, ScreenRect, ScreenSnapshot,
};
use nianova_store::{AppDataPaths, RunMode, SqliteAppStorage, StorageScope};
use tempfile::TempDir;

use super::*;

fn point(x: i32, y: i32) -> ScreenPoint {
    ScreenPoint { x, y }
}

fn rect(x: i32, y: i32, width: u32, height: u32) -> ScreenRect {
    ScreenRect {
        x,
        y,
        width,
        height,
    }
}

fn frame(id: u64, bounds: ScreenRect, dpi: u32, rgba: Vec<u8>) -> ScreenFrame {
    ScreenFrame::new(ScreenMonitor { id, bounds, dpi }, rgba).unwrap()
}

fn solid_frame(id: u64, bounds: ScreenRect, dpi: u32, rgba: [u8; 4]) -> ScreenFrame {
    frame(
        id,
        bounds,
        dpi,
        rgba.repeat(bounds.checked_capture_pixels().unwrap()),
    )
}

fn desktop(frames: Vec<ScreenFrame>) -> ScreenSnapshot {
    ScreenSnapshot::new(frames, point(0, 0)).unwrap()
}

fn decode(png: &[u8]) -> image::RgbaImage {
    image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .unwrap()
        .into_rgba8()
}

#[test]
fn cross_dpi_selection_composes_in_physical_pixels() {
    const LEFT: [u8; 4] = [29, 165, 67, 255];
    const RIGHT: [u8; 4] = [206, 114, 178, 255];
    let snapshot = desktop(vec![
        solid_frame(1, rect(-3000, 0, 3000, 1800), 144, LEFT),
        solid_frame(2, rect(0, 0, 1920, 1080), 96, RIGHT),
    ]);
    let selection = selection_from_drag(&snapshot, point(30, 80), point(-15, 60)).unwrap();
    assert_eq!(selection, rect(-15, 60, 45, 20));
    assert_eq!(
        selection_from_drag(&snapshot, point(-15, 60), point(30, 80)),
        Some(selection)
    );
    let output = compose_png(&snapshot, &Editor::new(selection)).unwrap();
    let pixels = decode(&output.png_bytes);
    assert_eq!(pixels.dimensions(), (45, 20));
    assert_eq!(pixels.get_pixel(14, 19).0, LEFT);
    assert_eq!(pixels.get_pixel(15, 19).0, RIGHT);
    assert!(selection_from_drag(&snapshot, point(10, 10), point(10, 20)).is_none());

    let with_gap = desktop(vec![
        solid_frame(1, rect(-3, 0, 2, 3), 144, LEFT),
        solid_frame(2, rect(1, 0, 2, 3), 96, RIGHT),
    ]);
    assert!(selection_from_drag(&with_gap, point(-1, 0), point(1, 3)).is_none());
    let selection = selection_from_drag(&with_gap, point(-5, -4), point(8, 6)).unwrap();
    assert_eq!(selection, rect(-3, 0, 6, 3));
    let pixels = decode(
        &compose_png(&with_gap, &Editor::new(selection))
            .unwrap()
            .png_bytes,
    );
    assert_eq!(pixels.get_pixel(1, 1).0, LEFT);
    assert_eq!(pixels.get_pixel(2, 1).0, [0; 4]);
    assert_eq!(pixels.get_pixel(3, 1).0, [0; 4]);
    assert_eq!(pixels.get_pixel(4, 1).0, RIGHT);
}

#[test]
fn mixed_display_crop_preserves_normalized_pixels() {
    const GRAYS: [u8; 5] = [118, 188, 240, 250, 253];
    let right = GRAYS.map(|gray| [gray, gray, gray, 255]).concat().repeat(2);
    let snapshot = desktop(vec![
        solid_frame(1, rect(-4, 0, 4, 2), 96, [255, 0, 0, 255]),
        frame(2, rect(0, 0, 5, 2), 144, right),
    ]);
    let output = compose_png(&snapshot, &Editor::new(rect(-2, 0, 7, 2))).unwrap();
    let png_reader = png::Decoder::new(Cursor::new(output.png_bytes.as_ref()))
        .read_info()
        .unwrap();
    assert!(png_reader.info().srgb.is_some());
    let pixels = decode(&output.png_bytes);
    for y in 0..2 {
        assert_eq!(pixels.get_pixel(0, y).0, [255, 0, 0, 255]);
        assert_eq!(pixels.get_pixel(1, y).0, [255, 0, 0, 255]);
        for (offset, gray) in GRAYS.iter().copied().enumerate() {
            assert_eq!(
                pixels.get_pixel(2 + offset as u32, y).0,
                [gray, gray, gray, 255]
            );
        }
    }
}

#[test]
fn overlapping_mosaic_resamples_frozen_pixels() {
    let pixels = [0, 120]
        .into_iter()
        .map(|gray| [gray, gray, gray, 255])
        .collect::<Vec<_>>()
        .concat()
        .repeat(24 * 24 / 2);
    let snapshot = desktop(vec![frame(1, rect(20, -10, 24, 24), 96, pixels)]);
    let mut editor = Editor::new(rect(20, -10, 24, 24));
    editor.push(Annotation::Mosaic {
        bounds: rect(0, 0, 8, 10),
        block_size: 12,
    });
    let once = decode(&compose_png(&snapshot, &editor).unwrap().png_bytes);
    assert_eq!(once.get_pixel(0, 0).0, [60, 60, 60, 255]);
    editor.push(Annotation::Mosaic {
        bounds: rect(0, 0, 8, 10),
        block_size: 12,
    });
    assert_eq!(
        decode(&compose_png(&snapshot, &editor).unwrap().png_bytes),
        once
    );
    assert!(editor.undo());
    assert!(editor.redo());
    assert_eq!(
        decode(&compose_png(&snapshot, &editor).unwrap().png_bytes),
        once
    );
}

#[test]
fn mosaic_layers_leave_monitor_gaps_transparent() {
    let color = [25, 120, 200, 255];
    let snapshot = desktop(vec![
        solid_frame(1, rect(-5, 0, 4, 3), 144, color),
        solid_frame(2, rect(1, 0, 4, 3), 96, color),
    ]);
    let selection = rect(-5, 0, 10, 3);
    let mosaic = Annotation::Mosaic {
        bounds: rect(0, 0, 10, 3),
        block_size: 12,
    };
    let layer = render_annotation_layer(&snapshot, selection, &mosaic)
        .unwrap()
        .unwrap();
    assert_eq!(layer.bounds, rect(0, 0, 10, 3));
    assert_eq!(&layer.rgba[16..24], &[0; 8]);
    let mut editor = Editor::new(selection);
    editor.push(mosaic);
    let png = decode(&compose_png(&snapshot, &editor).unwrap().png_bytes);
    assert_eq!(png.get_pixel(3, 1).0, color);
    assert_eq!(png.get_pixel(4, 1).0, [0; 4]);
    assert_eq!(png.get_pixel(5, 1).0, [0; 4]);
    assert_eq!(png.get_pixel(6, 1).0, color);
}

#[test]
fn editor_tests_cover_tools_and_stack() {
    let selection = rect(-20, 10, 100, 75);
    let base = [21, 37, 56, 255];
    let snapshot = desktop(vec![solid_frame(1, selection, 96, base)]);
    let mut editor = Editor::new(selection);
    let defaults = ToolOptions::default();
    assert!(!editor.undo());
    assert!(!editor.redo());
    editor.push(Annotation::Rect {
        bounds: rect(-5, 8, 20, 10),
        color: defaults.color,
        stroke_width: defaults.stroke_width,
        fill: defaults.rect_fill,
    });
    editor.push(Annotation::Arrow {
        start: point(20, 20),
        end: point(45, 20),
        color: defaults.color,
        stroke_width: defaults.stroke_width,
    });
    editor.push(Annotation::Brush {
        points: vec![point(2, 32), point(15, 32)],
        color: defaults.color,
        stroke_width: defaults.stroke_width,
    });
    editor.push(Annotation::Text {
        origin: point(49, 12),
        value: "Aa".into(),
        color: defaults.color,
        font_size: defaults.font_size,
    });
    assert_eq!(editor.annotations().len(), 4);
    let rgba = decode(&compose_png(&snapshot, &editor).unwrap().png_bytes);
    assert_ne!(rgba.get_pixel(0, 8).0, base);
    assert_ne!(rgba.get_pixel(30, 20).0, base);
    assert_ne!(rgba.get_pixel(38, 16).0, base);
    assert_ne!(rgba.get_pixel(9, 32).0, base);
    assert!((49..90).any(|x| (13..36).any(|y| rgba.get_pixel(x, y).0 != base)));
    assert_eq!(rgba.get_pixel(99, 74).0, base);
    assert!(editor.undo());
    assert!(editor.redo());
    assert!(editor.undo());
    editor.push(Annotation::Brush {
        points: vec![point(48, 35)],
        color: defaults.color,
        stroke_width: defaults.stroke_width,
    });
    assert!(!editor.redo());
    assert_eq!(editor.selection(), selection);
}

struct MemoryImage {
    bytes: Vec<u8>,
    truncated: bool,
}

impl HostFileReader for MemoryImage {
    fn file_size(&self, _path: &Path) -> Result<u64> {
        Ok(self.bytes.len() as u64)
    }

    fn read_prefix(&self, _path: &Path, max_bytes: usize) -> Result<FilePrefixRead> {
        assert_eq!(max_bytes, 32 * 1024 * 1024);
        Ok(FilePrefixRead {
            bytes: self.bytes.clone(),
            truncated: self.truncated,
        })
    }

    fn read_chunk(&self, _path: &Path, _offset: u64, _max_bytes: usize) -> Result<FileChunkRead> {
        unreachable!("image decoding uses the bounded file prefix")
    }
}

#[test]
fn pin_file_limits_and_formats() {
    let path = Path::new("image.bmp");
    let sample = image::RgbaImage::from_pixel(4, 3, image::Rgba([41, 97, 171, 255]));
    let mut bmp = Cursor::new(Vec::new());
    sample.write_to(&mut bmp, image::ImageFormat::Bmp).unwrap();
    let bmp = bmp.into_inner();
    let image = load_image_png(
        &MemoryImage {
            bytes: bmp.clone(),
            truncated: false,
        },
        path,
    )
    .unwrap();
    assert_eq!((image.width, image.height), (4, 3));
    assert_eq!(decode(&image.png_bytes), sample);
    assert!(
        load_image_png(
            &MemoryImage {
                bytes: bmp.clone(),
                truncated: true
            },
            path
        )
        .is_err()
    );
    let mut oversized_bmp = bmp;
    oversized_bmp[18..22].copy_from_slice(&8193_u32.to_le_bytes());
    oversized_bmp[22..26].copy_from_slice(&8193_u32.to_le_bytes());
    assert!(
        load_image_png(
            &MemoryImage {
                bytes: oversized_bmp,
                truncated: false
            },
            path
        )
        .is_err()
    );
    assert!(
        load_image_png(
            &MemoryImage {
                bytes: b"not image bytes".to_vec(),
                truncated: false
            },
            path
        )
        .is_err()
    );
}

#[test]
fn pin_file_converts_embedded_adobe_rgb_profile_to_srgb() {
    let profile = moxcms::ColorProfile::new_adobe_rgb().encode().unwrap();
    let mut png = Vec::new();
    let mut info = png::Info::with_size(1, 1);
    info.color_type = png::ColorType::Rgba;
    info.icc_profile = Some(profile.into());
    let adobe_rgb = [128, 64, 80, 201];
    {
        let mut encoder = png::Encoder::with_info(&mut png, info)
            .unwrap()
            .write_header()
            .unwrap();
        encoder.write_image_data(&adobe_rgb).unwrap();
        encoder.finish().unwrap();
    }
    let normalized = load_image_png(
        &MemoryImage {
            bytes: png,
            truncated: false,
        },
        Path::new("adobe.png"),
    )
    .unwrap();
    let pixel = decode(&normalized.png_bytes).get_pixel(0, 0).0;
    // Adobe RGB gamma 563/256 and its standard D65-to-sRGB matrix.
    for (actual, expected) in pixel[..3].iter().zip([148_u8, 62, 80]) {
        assert!(
            actual.abs_diff(expected) <= 2,
            "converted pixel was {pixel:?}"
        );
    }
    assert_eq!(pixel[3], adobe_rgb[3]);
}

#[test]
fn pin_file_falls_back_gracefully_on_corrupted_icc_profile() {
    let mut png = Vec::new();
    let mut info = png::Info::with_size(1, 1);
    info.color_type = png::ColorType::Rgba;
    info.icc_profile = Some(vec![0xDE, 0xAD, 0xBE, 0xEF].into());
    let srgb = [64, 128, 192, 255];
    {
        let mut encoder = png::Encoder::with_info(&mut png, info)
            .unwrap()
            .write_header()
            .unwrap();
        encoder.write_image_data(&srgb).unwrap();
        encoder.finish().unwrap();
    }
    let normalized = load_image_png(
        &MemoryImage {
            bytes: png,
            truncated: false,
        },
        Path::new("broken-icc.png"),
    )
    .unwrap();
    assert_eq!(decode(&normalized.png_bytes).get_pixel(0, 0).0, srgb);
}

struct ContextGate(ExtensionManifest);

impl NianovaExtension for ContextGate {
    fn manifest(&self) -> &ExtensionManifest {
        &self.0
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        host.claim_capability(HostCapability::AdvancedContextMenu)
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

const GATE: &str = "test.context-gate";

struct TestScreenCapture;

impl HostScreenCapture for TestScreenCapture {
    fn capture_desktop(&self) -> Result<ScreenSnapshot> {
        Ok(desktop(vec![solid_frame(
            1,
            rect(0, 0, 1, 1),
            96,
            [0, 0, 0, 255],
        )]))
    }
}

struct TestOcrBackend {
    recognize_calls: AtomicUsize,
}

impl Default for TestOcrBackend {
    fn default() -> Self {
        Self {
            recognize_calls: AtomicUsize::new(0),
        }
    }
}

impl HostOcr for TestOcrBackend {
    fn list_engines(&self) -> Vec<OcrEngineInfo> {
        vec![OcrEngineInfo {
            id: OCR_ENGINE_SYSTEM.into(),
            display_name: "Mock OCR".into(),
            description: "test OCR backend".into(),
            requires_model: false,
            installed_bytes: None,
            status: OcrEngineStatus::Ready,
            languages: vec![nianova_ext_sdk::OcrLanguageInfo {
                tag: OCR_LANGUAGE_AUTO.into(),
                display_name: "Auto".into(),
            }],
        }]
    }

    fn recognize(&self, request: OcrRequest) -> Result<OcrResult> {
        self.recognize_calls.fetch_add(1, Ordering::SeqCst);
        Ok(OcrResult {
            engine_id: request
                .engine_id
                .unwrap_or_else(|| OCR_ENGINE_SYSTEM.to_owned()),
            language: request.language,
            text: "mock text".into(),
            lines: Vec::new(),
            elapsed_ms: 3,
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
        Ok(OcrStatusSubscription::noop())
    }
}

fn manager(dir: &TempDir) -> ExtensionManager {
    manager_with_ocr(dir, Arc::new(TestOcrBackend::default()))
}

fn manager_with_ocr(dir: &TempDir, ocr: Arc<TestOcrBackend>) -> ExtensionManager {
    let storage = SqliteAppStorage::open(AppDataPaths {
        mode: RunMode::Custom,
        scope: StorageScope::User,
        root: dir.path().to_owned(),
    })
    .unwrap();
    let mut manager = ExtensionManager::new(Arc::new(storage), EventBus::new());
    manager.set_screen_capture_backend(Arc::new(TestScreenCapture));
    manager.set_ocr_backend(ocr);
    manager.register(Box::new(CoreExtension::new())).unwrap();
    manager
        .register(Box::new(ContextGate(ExtensionManifest {
            id: GATE.into(),
            display_name: "Context test gate".into(),
            version: "1.0.0".into(),
            api_version: EXT_API_VERSION,
            kind: ExtensionKind::OfficialExtension,
            description: "Enables advanced menu entries for capture tests".into(),
            icon_key: None,
            permissions: Vec::new(),
            can_disable: true,
            default_enabled: true,
        })))
        .unwrap();
    manager
}

fn test_file(extension: &str, is_dir: bool) -> FileEntry {
    FileEntry {
        id: 1,
        name: format!("picture.{extension}"),
        path: format!(r"C:docspicture.{extension}"),
        parent_dir: r"C:docs".into(),
        extension: extension.into(),
        category: FileCategory::Image,
        size_bytes: 42,
        modified_ts: 0,
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

#[test]
fn capture_contributions_follow_lifecycle() {
    let dir = TempDir::new().unwrap();
    let mut manager = manager(&dir);
    let extension = CaptureExtension::new();
    let service = extension.service();
    assert_eq!(extension.manifest().kind, ExtensionKind::OfficialFeature);
    assert_eq!(extension.manifest().display_name, "截图编辑贴图");
    assert_eq!(
        extension.manifest().permissions,
        [
            Permission::ScreenCapture,
            Permission::Ocr,
            Permission::ClipboardWrite,
            Permission::FileRead,
            Permission::FileOps,
            Permission::GlobalHotkey,
            Permission::Storage,
        ]
    );
    manager.register(Box::new(extension)).unwrap();
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    let initial_runtime = service.runtime().unwrap();
    assert!(initial_runtime.is_active());
    let entries = |m: &ExtensionManager| {
        m.official_tray_entries()
            .into_iter()
            .filter(|entry| entry.id == TRAY_CAPTURE_ENTRY)
            .count()
    };
    let key_list = |m: &ExtensionManager| {
        m.hotkeys()
            .list()
            .into_iter()
            .filter(|key| [HOTKEY_CAPTURE_START, HOTKEY_CAPTURE_PIN].contains(&key.id.as_str()))
            .map(|key| (key.current.display(), key.command_id))
            .collect::<BTreeMap<_, _>>()
    };
    let image_file = test_file("PNG", false);
    let actions = |m: &ExtensionManager, file: &FileEntry| {
        m.resolved_context_actions_for(file)
            .2
            .into_iter()
            .filter(|action| action.action.id == ACTION_CAPTURE_PIN_IMAGE)
            .count()
    };
    assert_eq!(entries(&manager), 1);
    assert_eq!(
        key_list(&manager),
        BTreeMap::from([
            ("Alt+A".into(), CMD_CAPTURE_START.into()),
            ("Alt+P".into(), CMD_CAPTURE_PIN.into()),
        ])
    );
    assert_eq!(actions(&manager, &image_file), 1);
    assert_eq!(actions(&manager, &test_file("jpg", true)), 0);
    assert_eq!(actions(&manager, &test_file("pdf", false)), 0);

    manager.set_enabled(GATE, false).unwrap();
    assert_eq!(actions(&manager, &image_file), 0);
    assert_eq!(entries(&manager), 1);
    assert_eq!(key_list(&manager).len(), 2);
    manager.set_enabled(GATE, true).unwrap();
    assert_eq!(actions(&manager, &image_file), 1);

    manager.set_enabled(EXT_CAPTURE_ID, false).unwrap();
    assert!(service.runtime().is_none());
    assert!(!initial_runtime.is_active());
    assert_eq!(entries(&manager), 0);
    assert!(key_list(&manager).is_empty());
    assert_eq!(actions(&manager, &image_file), 0);
    let declared = manager
        .all_hotkey_slots()
        .into_iter()
        .filter(|s| [HOTKEY_CAPTURE_START, HOTKEY_CAPTURE_PIN].contains(&s.id.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(declared.len(), 2);
    assert!(declared.iter().all(|s| !s.extension_enabled));

    manager.set_enabled(EXT_CAPTURE_ID, true).unwrap();
    assert!(!initial_runtime.is_active());
    assert!(service.runtime().unwrap().is_active());
    assert!(!service.hide_own_windows());
    manager
        .ui_storage_for(EXT_CAPTURE_ID)
        .unwrap()
        .set_setting_json(SETTING_HIDE_OWN_WINDOWS_KEY, serde_json::json!(true))
        .unwrap();
    manager.notify_settings_changed(EXT_CAPTURE_ID);
    assert!(service.hide_own_windows());
    assert_eq!(entries(&manager), 1);
    assert_eq!(key_list(&manager).len(), 2);
    assert_eq!(actions(&manager, &image_file), 1);
}

#[test]
fn conflicting_alt_p_rolls_back_first_hotkey_and_other_contributions() {
    let dir = TempDir::new().unwrap();
    let mut manager = manager(&dir);
    let extension = CaptureExtension::new();
    let service = extension.service();
    manager.register(Box::new(extension)).unwrap();
    manager.activate_all(
        &BTreeSet::new(),
        &BTreeMap::from([(
            CMD_SEARCH_TOGGLE.into(),
            HotkeySpec::parse("Alt+P").unwrap(),
        )]),
    );
    assert!(matches!(
        manager.set_enabled(EXT_CAPTURE_ID, true),
        Err(NianovaError::Conflict(_))
    ));
    assert!(service.runtime().is_none());
    assert!(
        manager
            .official_tray_entries()
            .iter()
            .all(|entry| entry.id != TRAY_CAPTURE_ENTRY)
    );
    assert!(
        manager
            .hotkeys()
            .list()
            .iter()
            .all(|key| key.id != HOTKEY_CAPTURE_START)
    );
    assert!(
        manager
            .resolved_context_actions_for(&test_file("png", false))
            .2
            .is_empty()
    );
    assert!(matches!(
        manager.execute_command(CMD_CAPTURE_START, None),
        Err(NianovaError::NotFound(_))
    ));
}

fn channel_close(actual: u8, expected: u8) -> bool {
    actual.abs_diff(expected) <= 2
}

#[test]
fn styled_annotations_apply_color_stroke_fill_mosaic_and_text_options() {
    let defaults = ToolOptions::default();
    assert_eq!(defaults.color, DEFAULT_ANNOTATION_COLOR);
    assert_eq!(defaults.stroke_width, 3);
    assert_eq!(defaults.rect_fill, RectFill::Outline);
    assert_eq!(defaults.mosaic_block, 12);
    assert_eq!(defaults.font_size, 22);
    assert_eq!(STROKE_WIDTH_PRESETS.map(|(_, width)| width), [2, 3, 6, 10]);
    assert_eq!(MOSAIC_BLOCK_PRESETS.map(|(_, block)| block), [8, 12, 20]);
    assert_eq!(TEXT_SIZE_PRESETS.map(|(_, size)| size), [16, 22, 30, 40]);
    assert_eq!(ANNOTATION_COLORS[0].1, DEFAULT_ANNOTATION_COLOR);

    // 10px stroke centered on the selection edges must paint up to its inner half-width
    // without being clipped away by the annotation layer bounds.
    let base = [12, 34, 56, 255];
    let edge_snapshot = desktop(vec![solid_frame(1, rect(0, 0, 100, 80), 96, base)]);
    let stroke_color = [230, 40, 70];
    let mut edge_editor = Editor::new(rect(0, 0, 100, 80));
    edge_editor.push(Annotation::Brush {
        points: vec![point(20, 0), point(80, 0)],
        color: stroke_color,
        stroke_width: 10,
    });
    edge_editor.push(Annotation::Brush {
        points: vec![point(0, 20), point(0, 60)],
        color: stroke_color,
        stroke_width: 10,
    });
    edge_editor.push(Annotation::Brush {
        points: vec![point(100, 20), point(100, 60)],
        color: stroke_color,
        stroke_width: 10,
    });
    edge_editor.push(Annotation::Brush {
        points: vec![point(20, 80), point(80, 80)],
        color: stroke_color,
        stroke_width: 10,
    });
    let edge_png = decode(&compose_png(&edge_snapshot, &edge_editor).unwrap().png_bytes);
    for pos in [
        (50, 0),
        (50, 4),
        (0, 40),
        (4, 40),
        (99, 40),
        (96, 40),
        (50, 79),
        (50, 76),
    ] {
        assert_eq!(edge_png.get_pixel(pos.0, pos.1).0, [230, 40, 70, 255]);
    }
    for pos in [(50, 6), (6, 40), (93, 40), (50, 73), (80, 20)] {
        assert_eq!(edge_png.get_pixel(pos.0, pos.1).0, base);
    }

    // Rect fill modes on a contrasting opaque background. Stroke is centered on the
    // path outline, so a 4px stroke on x=10 covers physical pixels [8, 12).
    let fill_base = [100, 50, 200, 255];
    let fill_color = [200, 40, 20];
    let fill_snapshot = desktop(vec![solid_frame(1, rect(0, 0, 100, 80), 96, fill_base)]);
    let rect_bounds = rect(10, 10, 50, 40);
    let mut outline_editor = Editor::new(rect(0, 0, 100, 80));
    outline_editor.push(Annotation::Rect {
        bounds: rect_bounds,
        color: fill_color,
        stroke_width: 4,
        fill: RectFill::Outline,
    });
    let outline_png = decode(
        &compose_png(&fill_snapshot, &outline_editor)
            .unwrap()
            .png_bytes,
    );
    assert_eq!(outline_png.get_pixel(8, 30).0, [200, 40, 20, 255]);
    assert_eq!(outline_png.get_pixel(10, 30).0, [200, 40, 20, 255]);
    assert_eq!(outline_png.get_pixel(11, 30).0, [200, 40, 20, 255]);
    assert_eq!(outline_png.get_pixel(7, 30).0, fill_base);
    assert_eq!(outline_png.get_pixel(35, 30).0, fill_base);

    let mut translucent_editor = Editor::new(rect(0, 0, 100, 80));
    translucent_editor.push(Annotation::Rect {
        bounds: rect_bounds,
        color: fill_color,
        stroke_width: 4,
        fill: RectFill::Translucent,
    });
    let translucent_png = decode(
        &compose_png(&fill_snapshot, &translucent_editor)
            .unwrap()
            .png_bytes,
    );
    assert_eq!(translucent_png.get_pixel(10, 30).0, [200, 40, 20, 255]);
    assert_eq!(translucent_png.get_pixel(11, 30).0, [200, 40, 20, 255]);
    let interior = translucent_png.get_pixel(35, 30).0;
    let expected = [
        ((200_u32 * 72 + 100 * 183 + 127) / 255) as u8,
        ((40_u32 * 72 + 50 * 183 + 127) / 255) as u8,
        ((20_u32 * 72 + 200 * 183 + 127) / 255) as u8,
        255,
    ];
    for index in 0..3 {
        assert!(
            channel_close(interior[index], expected[index]),
            "translucent pixel {interior:?} expected alpha-72 blend near {expected:?}"
        );
    }
    assert_eq!(interior[3], 255);
    assert_ne!(interior, fill_base);
    assert_ne!(interior, [200, 40, 20, 255]);

    let mut solid_editor = Editor::new(rect(0, 0, 100, 80));
    solid_editor.push(Annotation::Rect {
        bounds: rect_bounds,
        color: fill_color,
        stroke_width: 4,
        fill: RectFill::Solid,
    });
    let solid_png = decode(
        &compose_png(&fill_snapshot, &solid_editor)
            .unwrap()
            .png_bytes,
    );
    assert_eq!(solid_png.get_pixel(35, 30).0, [200, 40, 20, 255]);
    assert_eq!(solid_png.get_pixel(11, 11).0, [200, 40, 20, 255]);
    assert_eq!(solid_png.get_pixel(5, 5).0, fill_base);

    // Mosaic granularity 8/12/20: uniform blocks, distinct granularity, frozen sampling,
    // overlap without double-blurring, and transparent monitor gaps.
    let mut pattern = Vec::new();
    let mut grays = Vec::with_capacity(120 * 120);
    for y in 0..120_u32 {
        for x in 0..120_u32 {
            let gray = (x.wrapping_mul(73) ^ y.wrapping_mul(151)).wrapping_add(41) % 251;
            grays.push(gray);
            pattern.extend_from_slice(&[gray as u8, gray as u8, gray as u8, 255]);
        }
    }
    let mosaic_snapshot = desktop(vec![frame(1, rect(0, 0, 120, 120), 96, pattern)]);
    let mosaic_selection = rect(0, 0, 120, 120);
    let mut layers = Vec::new();
    for block_size in [8_u16, 12, 20] {
        let layer = render_annotation_layer(
            &mosaic_snapshot,
            mosaic_selection,
            &Annotation::Mosaic {
                bounds: mosaic_selection,
                block_size,
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(layer.bounds, rect(0, 0, 120, 120));
        let block = u32::from(block_size);
        let mut block_colors = BTreeSet::new();
        let mut mosaic_changed_pixels = 0_usize;
        for ty in (0..120_u32).step_by(block as usize) {
            for tx in (0..120_u32).step_by(block as usize) {
                let mut sum = 0_u32;
                let mut count = 0_u32;
                let mut source_min = 255_u32;
                let mut source_max = 0_u32;
                for y in ty..ty + block {
                    for x in tx..tx + block {
                        let gray = grays[(y * 120 + x) as usize];
                        sum += gray;
                        count += 1;
                        source_min = source_min.min(gray);
                        source_max = source_max.max(gray);
                    }
                }
                assert!(
                    source_max > source_min,
                    "test pattern block ({tx},{ty}) unexpectedly lacks variance"
                );
                let avg = ((sum + count / 2) / count) as u8;
                for y in ty..ty + block {
                    for x in tx..tx + block {
                        let index = (y * 120 + x) as usize;
                        let offset = index * 4;
                        assert_eq!(
                            &layer.rgba[offset..offset + 4],
                            &[avg, avg, avg, 255],
                            "block ({tx},{ty}) size {block} must average frozen source pixels"
                        );
                        if u32::from(layer.rgba[offset]) != grays[index] {
                            mosaic_changed_pixels += 1;
                        }
                    }
                }
                block_colors.insert(avg);
            }
        }
        assert!(block_colors.len() > 1);
        assert!(mosaic_changed_pixels > 0);
        layers.push(layer.rgba);
    }
    assert_ne!(layers[0], layers[1]);
    assert_ne!(layers[1], layers[2]);
    assert_ne!(layers[0], layers[2]);

    let base_mosaic = Annotation::Mosaic {
        bounds: rect(0, 0, 120, 120),
        block_size: 20,
    };
    let top_mosaic = Annotation::Mosaic {
        bounds: rect(40, 40, 64, 64),
        block_size: 8,
    };
    let base_only = render_annotation_layer(&mosaic_snapshot, mosaic_selection, &base_mosaic)
        .unwrap()
        .unwrap();
    let top_only = render_annotation_layer(&mosaic_snapshot, mosaic_selection, &top_mosaic)
        .unwrap()
        .unwrap();
    let mut mosaic_editor = Editor::new(mosaic_selection);
    mosaic_editor.push(base_mosaic);
    mosaic_editor.push(top_mosaic);
    let stacked = decode(
        &compose_png(&mosaic_snapshot, &mosaic_editor)
            .unwrap()
            .png_bytes,
    );
    let mut overlap_differs = 0;
    for y in 40..104 {
        for x in 40..104 {
            let layer_offset = ((y - 40) * 64 + (x - 40)) as usize * 4;
            let base_offset = ((y - 40) * 120 + (x - 40)) as usize * 4;
            let expected = &top_only.rgba[layer_offset..layer_offset + 4];
            assert_eq!(stacked.get_pixel(x, y).0.as_slice(), expected);
            if base_only.rgba[base_offset..base_offset + 4] != expected[..] {
                overlap_differs += 1;
            }
        }
    }
    assert!(
        overlap_differs > 0,
        "overlap assertion did not exercise top mosaic"
    );

    let gap_snapshot = desktop(vec![
        solid_frame(1, rect(-10, 0, 10, 20), 96, [200, 30, 40, 255]),
        solid_frame(2, rect(4, 0, 10, 20), 96, [30, 200, 40, 255]),
    ]);
    let gap_layer = render_annotation_layer(
        &gap_snapshot,
        rect(-10, 0, 24, 20),
        &Annotation::Mosaic {
            bounds: rect(0, 0, 24, 20),
            block_size: 8,
        },
    )
    .unwrap()
    .unwrap();
    for y in 0..20_usize {
        for x in 0..24_usize {
            let offset = (y * 24 + x) * 4;
            let expected: [u8; 4] = if x < 8 {
                [200, 30, 40, 255]
            } else if (10..14).contains(&x) {
                [0, 0, 0, 0] // cross-monitor gap stays fully transparent
            } else if x < 16 {
                // Block [8, 16) straddles the gap: averages 2 red px (-2..0) + 2 green px (4..6),
                // skipping the transparent gap, and paints only visible monitor pixels.
                [115, 115, 40, 255]
            } else {
                [30, 200, 40, 255]
            };
            assert_eq!(
                gap_layer.rgba[offset..offset + 4],
                expected,
                "gap mosaic mismatch at local ({x},{y})"
            );
        }
    }

    // Text sizes 16/22/30/40 and exact 27px line pitch for 22px.
    let text_snapshot = desktop(vec![solid_frame(
        1,
        rect(0, 0, 200, 180),
        96,
        [0, 0, 0, 255],
    )]);
    let text_color = [40, 180, 90];
    let mut glyph_heights = Vec::new();
    for font_size in [16_u16, 22, 30, 40] {
        let layer = render_annotation_layer(
            &text_snapshot,
            rect(0, 0, 200, 180),
            &Annotation::Text {
                origin: point(10, 10),
                value: "H\nH".into(),
                color: text_color,
                font_size,
            },
        )
        .unwrap()
        .unwrap();
        let mut rows: Vec<i32> = (0..layer.bounds.height as i32)
            .filter(|row| {
                (0..layer.bounds.width as i32).any(|col| {
                    let offset = ((*row as u32 * layer.bounds.width + col as u32) * 4 + 3) as usize;
                    layer.rgba[offset] != 0
                })
            })
            .map(|row| layer.bounds.y + row)
            .collect();
        rows.sort_unstable();
        let mut groups: Vec<(i32, i32)> = Vec::new();
        for y in rows {
            if let Some(last) = groups.last_mut()
                && last.1 + 1 == y
            {
                last.1 = y;
            } else {
                groups.push((y, y));
            }
        }
        assert_eq!(
            groups.len(),
            2,
            "expected two text lines for font size {font_size}"
        );
        glyph_heights.push(groups[0].1 - groups[0].0 + 1);
        let pitch = groups[1].0 - groups[0].0;
        if font_size == 22 {
            assert_eq!(pitch, 27, "22px text must use 27px line height");
        }
        assert!(
            layer
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] == 255 && px[..3] == text_color),
            "custom text color missing for font size {font_size}"
        );
    }
    assert!(glyph_heights.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn selection_resize_all_eight_handles_and_flip() {
    let snapshot = desktop(vec![
        solid_frame(1, rect(-200, -100, 200, 150), 96, [10, 20, 30, 255]),
        solid_frame(2, rect(0, -100, 200, 150), 96, [40, 50, 60, 255]),
    ]);
    let initial = rect(-50, -40, 80, 60);
    for (handle, cursor, expected) in [
        (
            SelectionHandle::TopLeft,
            point(-80, -60),
            rect(-80, -60, 110, 80),
        ),
        (
            SelectionHandle::Top,
            point(-10, -70),
            rect(-50, -70, 80, 90),
        ),
        (
            SelectionHandle::TopRight,
            point(60, -70),
            rect(-50, -70, 110, 90),
        ),
        (
            SelectionHandle::Right,
            point(90, 0),
            rect(-50, -40, 140, 60),
        ),
        (
            SelectionHandle::BottomRight,
            point(80, 40),
            rect(-50, -40, 130, 80),
        ),
        (
            SelectionHandle::Bottom,
            point(0, 40),
            rect(-50, -40, 80, 80),
        ),
        (
            SelectionHandle::BottomLeft,
            point(-90, 40),
            rect(-90, -40, 120, 80),
        ),
        (
            SelectionHandle::Left,
            point(-120, 0),
            rect(-120, -40, 150, 60),
        ),
    ] {
        assert_eq!(
            resize_selection(&snapshot, initial, handle, cursor),
            Some(expected),
            "handle {handle:?}"
        );
    }

    // Dragging across the opposite edge flips the rectangle orientation.
    assert_eq!(
        resize_selection(&snapshot, initial, SelectionHandle::Left, point(80, 0)),
        Some(rect(30, -40, 50, 60))
    );
    assert_eq!(
        resize_selection(&snapshot, initial, SelectionHandle::Bottom, point(0, -90)),
        Some(rect(-50, -90, 80, 50))
    );
    // Flip combined with desktop envelope clamping.
    assert_eq!(
        resize_selection(
            &snapshot,
            initial,
            SelectionHandle::TopLeft,
            point(100, 100)
        ),
        Some(rect(30, 20, 70, 30))
    );

    // Negative-coordinate multi-monitor envelope clipping.
    let negative = desktop(vec![
        solid_frame(1, rect(-3000, 0, 3000, 1800), 96, [1, 2, 3, 255]),
        solid_frame(2, rect(0, 0, 1920, 1080), 144, [4, 5, 6, 255]),
    ]);
    assert_eq!(
        resize_selection(
            &negative,
            rect(-100, 50, 200, 100),
            SelectionHandle::TopLeft,
            point(-5000, -50),
        ),
        Some(rect(-3000, 0, 3100, 150))
    );

    // Single-pixel selection: resize down to 1x1, resize 1x1 within bounds, and reject zero area.
    let one_px = rect(10, 10, 1, 1);
    assert_eq!(
        resize_selection(&snapshot, one_px, SelectionHandle::Right, point(11, 10)),
        Some(one_px)
    );
    assert_eq!(
        resize_selection(&snapshot, one_px, SelectionHandle::Bottom, point(10, 11)),
        Some(one_px)
    );
    assert_eq!(
        resize_selection(
            &snapshot,
            rect(0, 0, 40, 40),
            SelectionHandle::BottomRight,
            point(1, 1)
        ),
        Some(rect(0, 0, 1, 1))
    );
    assert_eq!(
        resize_selection(&snapshot, one_px, SelectionHandle::Right, point(9, 10)),
        Some(rect(9, 10, 1, 1))
    );
    assert_eq!(
        resize_selection(&snapshot, one_px, SelectionHandle::Right, point(10, 10)),
        None
    );

    // Selection resized entirely into a cross-monitor gap has no monitor pixels.
    let with_gap = desktop(vec![
        solid_frame(1, rect(-20, 0, 10, 20), 96, [10, 0, 0, 255]),
        solid_frame(2, rect(10, 0, 10, 20), 96, [0, 20, 0, 255]),
    ]);
    let straddling = rect(-14, 0, 6, 10);
    assert_eq!(
        resize_selection(&with_gap, straddling, SelectionHandle::Left, point(-4, 5)),
        None
    );
    assert!(selection_from_drag(&with_gap, point(-9, 0), point(9, 10)).is_none());

    // Sparse monitors create a large envelope with tiny captured pixel totals, so the
    // capture pixel limit is enforced by resize/move rather than by snapshot creation.
    let sparse = desktop(vec![
        solid_frame(1, rect(-30_000, -30_000, 4, 4), 96, [1, 1, 1, 255]),
        solid_frame(2, rect(30_000, 30_000, 4, 4), 96, [2, 2, 2, 255]),
    ]);
    assert_eq!(
        resize_selection(
            &sparse,
            rect(-30_000, -30_000, 60_000, 60_000),
            SelectionHandle::BottomRight,
            point(29_000, 29_000),
        ),
        None
    );
    assert_eq!(
        move_selection(&sparse, rect(-30_000, -30_000, 10_000, 10_000), 0, 0,),
        None
    );
}

#[test]
fn selection_move_clamps_to_desktop_and_preserves_size() {
    let snapshot = desktop(vec![
        solid_frame(1, rect(-200, -100, 150, 120), 96, [10, 20, 30, 255]),
        solid_frame(2, rect(0, -100, 100, 120), 144, [40, 50, 60, 255]),
    ]);
    let initial = rect(-50, -40, 40, 30);
    let moved = move_selection(&snapshot, initial, 35, -15).unwrap();
    assert_eq!(moved, rect(-15, -55, 40, 30));
    assert_eq!((moved.width, moved.height), (initial.width, initial.height));

    let min_clamped = move_selection(&snapshot, initial, -10_000, -10_000).unwrap();
    assert_eq!(min_clamped, rect(-200, -100, 40, 30));
    assert_eq!((min_clamped.width, min_clamped.height), (40, 30));

    let max_clamped = move_selection(&snapshot, initial, i32::MAX, i32::MAX).unwrap();
    assert_eq!(max_clamped, rect(60, -10, 40, 30));
    assert_eq!((max_clamped.width, max_clamped.height), (40, 30));

    // Selection wider/taller than the envelope falls back to env_left / env_top.
    let oversized = rect(-50, -40, 500, 300);
    for (dx, dy) in [(10, 20), (i32::MIN, i32::MIN), (i32::MAX, i32::MAX)] {
        let moved = move_selection(&snapshot, oversized, dx, dy).unwrap();
        assert_eq!(moved, rect(-200, -100, 500, 300));
    }
    assert_eq!(move_selection(&snapshot, rect(0, 0, 0, 10), 1, 1), None);
}

#[test]
fn updating_selection_shifts_annotations_and_redo_stack() {
    let initial = rect(100, 200, 80, 60);
    let mut editor = Editor::new(initial);
    editor.push(Annotation::Rect {
        bounds: rect(10, 10, 20, 15),
        color: [200, 10, 20],
        stroke_width: 6,
        fill: RectFill::Translucent,
    });
    editor.push(Annotation::Arrow {
        start: point(5, 6),
        end: point(20, 25),
        color: [10, 200, 30],
        stroke_width: 4,
    });
    editor.push(Annotation::Brush {
        points: vec![point(1, 2), point(3, 4), point(5, 8)],
        color: [30, 40, 200],
        stroke_width: 10,
    });
    editor.push(Annotation::Mosaic {
        bounds: rect(2, 3, 12, 14),
        block_size: 20,
    });
    editor.push(Annotation::Text {
        origin: point(7, 9),
        value: "锚定".into(),
        color: [11, 22, 33],
        font_size: 30,
    });
    assert!(editor.undo()); // Text -> undone
    assert!(editor.undo()); // Mosaic -> undone (on top of Text)

    let next = rect(130, 185, 80, 60);
    editor.update_selection(next);
    assert_eq!(editor.selection(), next);
    // Selection moved by (+30, -15); relative coordinates move by (-30, +15) so the
    // absolute desktop position stays anchored.
    assert_eq!(
        editor.annotations(),
        [
            Annotation::Rect {
                bounds: rect(-20, 25, 20, 15),
                color: [200, 10, 20],
                stroke_width: 6,
                fill: RectFill::Translucent,
            },
            Annotation::Arrow {
                start: point(-25, 21),
                end: point(-10, 40),
                color: [10, 200, 30],
                stroke_width: 4,
            },
            Annotation::Brush {
                points: vec![point(-29, 17), point(-27, 19), point(-25, 23)],
                color: [30, 40, 200],
                stroke_width: 10,
            },
        ]
    );

    // Redo pulls translated items from the undone stack.
    assert!(editor.redo()); // Mosaic
    assert!(editor.redo()); // Text
    assert_eq!(editor.annotations().len(), 5);
    assert_eq!(
        editor.annotations()[3],
        Annotation::Mosaic {
            bounds: rect(-28, 18, 12, 14),
            block_size: 20,
        }
    );
    assert_eq!(
        editor.annotations()[4],
        Annotation::Text {
            origin: point(-23, 24),
            value: "锚定".into(),
            color: [11, 22, 33],
            font_size: 30,
        }
    );

    // A second selection update shifts both remaining active items and freshly undone items.
    assert!(editor.undo()); // Text back to undone at (-23, 24)
    let third = rect(90, 230, 80, 60); // from (130, 185) -> delta (-40, +45), relative shift (+40, -45)
    editor.update_selection(third);
    assert!(editor.redo());
    assert!(matches!(
        editor.annotations().last(),
        Some(Annotation::Text { origin, .. }) if *origin == point(17, -21)
    ));
    assert_eq!(editor.selection(), third);
    assert!(!editor.redo());
}

#[test]
fn m3_capture_deactivate_releases_fonts_and_reactivate_renders_identically() {
    let _serial = compose::fonts_test_guard();
    let dir = TempDir::new().unwrap();
    let mut manager = manager(&dir);
    let extension = CaptureExtension::new();
    let service = extension.service();
    manager.register(Box::new(extension)).unwrap();
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());
    assert!(service.runtime().is_some_and(|rt| rt.is_active()));

    let selection = rect(0, 0, 280, 70);
    let snapshot = desktop(vec![solid_frame(1, selection, 96, [250, 250, 250, 255])]);
    let mut editor = Editor::new(selection);
    editor.push(Annotation::Text {
        origin: point(8, 12),
        value: "停用释放 字体缓存".into(),
        color: [40, 80, 180],
        font_size: 24,
    });

    compose::release_font_cache();
    let baseline = compose_png(&snapshot, &editor).unwrap().png_bytes.to_vec();
    assert!(compose::fonts_cache_loaded());

    // Deactivate must free the process-wide font cache even without going through session close.
    manager.set_enabled(EXT_CAPTURE_ID, false).unwrap();
    assert!(service.runtime().is_none());
    assert!(
        !compose::fonts_cache_loaded(),
        "deactivate must release the font cache"
    );

    // Reactivate and verify text rendering is identical (cache re-populates cleanly).
    manager.set_enabled(EXT_CAPTURE_ID, true).unwrap();
    assert!(service.runtime().is_some_and(|rt| rt.is_active()));
    assert!(!compose::fonts_cache_loaded());
    let after_reactivate = compose_png(&snapshot, &editor).unwrap().png_bytes.to_vec();
    assert_eq!(after_reactivate, baseline);
    assert!(compose::fonts_cache_loaded());

    manager.set_enabled(EXT_CAPTURE_ID, false).unwrap();
    assert!(!compose::fonts_cache_loaded());
}

#[test]
fn capture_config_defaults_and_ocr_settings_sync_on_change() {
    let defaults = CaptureConfig::default();
    assert_eq!(defaults.ocr_engine, "system");
    assert_eq!(defaults.ocr_language, "auto");
    assert!(!defaults.ocr_auto_copy);
    assert!(!defaults.hide_own_windows);

    let dir = TempDir::new().unwrap();
    let mut manager = manager(&dir);
    let extension = CaptureExtension::new();
    let service = extension.service();
    manager.register(Box::new(extension)).unwrap();
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let initial = service.config();
    assert_eq!(initial.ocr_engine, OCR_ENGINE_SYSTEM);
    assert_eq!(initial.ocr_language, OCR_LANGUAGE_AUTO);
    assert!(!initial.ocr_auto_copy);

    let storage = manager.ui_storage_for(EXT_CAPTURE_ID).unwrap();
    storage
        .set_setting_json(SETTING_OCR_ENGINE_KEY, serde_json::json!("ppocr-v6-tiny"))
        .unwrap();
    storage
        .set_setting_json(SETTING_OCR_LANGUAGE_KEY, serde_json::json!("zh-Hans-CN"))
        .unwrap();
    storage
        .set_setting_json(SETTING_OCR_AUTO_COPY_KEY, serde_json::json!(true))
        .unwrap();
    manager.notify_settings_changed(EXT_CAPTURE_ID);

    let updated = service.config();
    assert_eq!(updated.ocr_engine, "ppocr-v6-tiny");
    assert_eq!(updated.ocr_language, "zh-Hans-CN");
    assert!(updated.ocr_auto_copy);

    // Values are trimmed on load, and empty/non-string values fall back to defaults.
    storage
        .set_setting_json(
            SETTING_OCR_ENGINE_KEY,
            serde_json::json!("  custom-engine  "),
        )
        .unwrap();
    storage
        .set_setting_json(SETTING_OCR_LANGUAGE_KEY, serde_json::json!("   "))
        .unwrap();
    manager.notify_settings_changed(EXT_CAPTURE_ID);
    assert_eq!(service.config().ocr_engine, "custom-engine");
    assert_eq!(service.config().ocr_language, OCR_LANGUAGE_AUTO);

    storage
        .set_setting_json(SETTING_OCR_ENGINE_KEY, serde_json::json!(42))
        .unwrap();
    storage
        .set_setting_json(SETTING_OCR_AUTO_COPY_KEY, serde_json::json!("yes"))
        .unwrap();
    manager.notify_settings_changed(EXT_CAPTURE_ID);
    assert_eq!(service.config().ocr_engine, OCR_ENGINE_SYSTEM);
    assert!(!service.config().ocr_auto_copy);
}

#[test]
fn ocr_handle_is_permission_checked_and_revoked_permanently_on_deactivate() {
    let dir = TempDir::new().unwrap();
    let backend = Arc::new(TestOcrBackend::default());
    let mut manager = manager_with_ocr(&dir, Arc::clone(&backend));
    let extension = CaptureExtension::new();
    let service = extension.service();
    manager.register(Box::new(extension)).unwrap();
    manager.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let runtime = service.runtime().expect("capture activates");
    let ocr = Arc::clone(&runtime.ocr);
    let request = OcrRequest {
        image: OcrImage::new(2, 2, vec![255; 16]).unwrap(),
        engine_id: None,
        language: None,
    };
    assert!(!ocr.list_engines().is_empty());
    assert_eq!(ocr.recognize(request.clone()).unwrap().text, "mock text");
    assert_eq!(backend.recognize_calls.load(Ordering::SeqCst), 1);

    manager.set_enabled(EXT_CAPTURE_ID, false).unwrap();
    assert!(!runtime.is_active());
    assert!(service.runtime().is_none());
    assert!(ocr.list_engines().is_empty());
    assert!(matches!(
        ocr.recognize(request.clone()),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        ocr.start_model_download("system"),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        ocr.cancel_model_download("system"),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        ocr.delete_model("system"),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        ocr.subscribe_status(Arc::new(|| {})),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert_eq!(
        backend.recognize_calls.load(Ordering::SeqCst),
        1,
        "revoked handle must never reach the host backend"
    );

    // A fresh activation yields a working runtime, but the previously held handle stays revoked.
    manager.set_enabled(EXT_CAPTURE_ID, true).unwrap();
    let new_runtime = service.runtime().unwrap();
    assert!(new_runtime.is_active());
    assert!(!Arc::ptr_eq(&runtime.ocr, &new_runtime.ocr));
    assert!(new_runtime.ocr.recognize(request.clone()).is_ok());
    assert!(matches!(
        ocr.recognize(request),
        Err(NianovaError::PermissionDenied(_))
    ));
}

#[test]
fn crop_for_ocr_drops_non_mosaic_annotations_and_keeps_mosaic() {
    let monitor_rect = rect(40, -20, 120, 100);
    let mut rgba = Vec::with_capacity(120 * 100 * 4);
    for y in 0..100_u32 {
        for x in 0..120_u32 {
            let value: u8 = if (x / 2 + y / 2) % 2 == 0 { 0 } else { 255 };
            rgba.extend_from_slice(&[value, value.wrapping_add((y % 7) as u8), value, 255]);
        }
    }
    let snapshot = desktop(vec![frame(1, monitor_rect, 96, rgba.clone())]);
    let selection = rect(50, -10, 80, 60);
    let plain = crop_for_ocr(&snapshot, &Editor::new(selection)).unwrap();
    assert_eq!((plain.width, plain.height), (80, 60));
    assert_eq!(plain.rgba.len(), 80 * 60 * 4);

    // Verify physical crop origin against raw frozen monitor pixels (checkerboard values 0/255).
    let raw_at = |mx: usize, my: usize| -> [u8; 4] {
        let offset = (my * 120 + mx) * 4;
        rgba[offset..offset + 4].try_into().unwrap()
    };
    for (lx, ly) in [(0_usize, 0_usize), (7, 9), (30, 40), (79, 59)] {
        let mx = (selection.x - monitor_rect.x) as usize + lx;
        let my = (selection.y - monitor_rect.y) as usize + ly;
        let actual = &plain.rgba[((ly * 80 + lx) * 4) as usize..][..4];
        assert_eq!(actual, &raw_at(mx, my), "frozen crop pixel ({lx},{ly})");
    }

    let mut editor = Editor::new(selection);
    editor.push(Annotation::Rect {
        bounds: rect(0, 0, 20, 15),
        color: [230, 20, 40],
        stroke_width: 4,
        fill: RectFill::Solid,
    });
    editor.push(Annotation::Arrow {
        start: point(2, 20),
        end: point(26, 24),
        color: [20, 220, 40],
        stroke_width: 4,
    });
    editor.push(Annotation::Brush {
        points: vec![point(4, 30), point(16, 34), point(28, 30)],
        color: [30, 40, 230],
        stroke_width: 6,
    });
    editor.push(Annotation::Text {
        origin: point(2, 38),
        value: "注记 XYZ".into(),
        color: [240, 30, 200],
        font_size: 14,
    });
    let mosaic_rect = rect(40, 30, 32, 24);
    editor.push(Annotation::Mosaic {
        bounds: mosaic_rect,
        block_size: 8,
    });

    // Sanity check: regular export is visibly polluted by annotations outside the mosaic area.
    let exported = decode(&compose_png(&snapshot, &editor).unwrap().png_bytes);
    assert_ne!(
        exported.get_pixel(5, 5).0,
        raw_at(
            (selection.x - monitor_rect.x) as usize + 5,
            (selection.y - monitor_rect.y) as usize + 5
        ),
        "sanity: solid rect annotation paints over composed PNG"
    );

    let ocr_image = crop_for_ocr(&snapshot, &editor).unwrap();
    assert_eq!((ocr_image.width, ocr_image.height), (80, 60));
    assert_eq!(ocr_image.rgba.len(), 80 * 60 * 4);

    for ly in 0..60_usize {
        for lx in 0..80_usize {
            let offset = (ly * 80 + lx) * 4;
            let in_mosaic = (40..72).contains(&(lx as i32)) && (30..54).contains(&(ly as i32));
            if in_mosaic {
                assert_ne!(
                    &ocr_image.rgba[offset..offset + 4],
                    &plain.rgba[offset..offset + 4],
                    "mosaic region pixel ({lx},{ly}) must be anonymized"
                );
            } else {
                assert_eq!(
                    &ocr_image.rgba[offset..offset + 4],
                    &plain.rgba[offset..offset + 4],
                    "non-mosaic pixel ({lx},{ly}) must equal untouched frozen frame"
                );
            }
        }
    }
}

#[test]
fn decode_png_for_ocr_decodes_rgba8_and_rejects_bad_or_mismatched_input() {
    let width = 4_u32;
    let height = 3_u32;
    let mut pixels = Vec::new();
    for i in 0..(width * height) {
        pixels.extend_from_slice(&[
            (i * 17 % 256) as u8,
            (255 - i * 11 % 256) as u8,
            (i * 31 % 256) as u8,
            (255 - i * 37 % 256) as u8,
        ]);
    }
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
    }
    let image = CaptureImage {
        png_bytes: png_bytes.clone().into(),
        width,
        height,
    };
    let decoded = decode_png_for_ocr(&image).unwrap();
    assert_eq!((decoded.width, decoded.height), (width, height));
    assert_eq!(decoded.rgba, pixels);

    let corrupted = CaptureImage {
        png_bytes: b"not a png payload at all".to_vec().into(),
        width,
        height,
    };
    assert!(matches!(
        decode_png_for_ocr(&corrupted),
        Err(NianovaError::InvalidInput(_))
    ));

    let truncated = CaptureImage {
        png_bytes: png_bytes[..png_bytes.len() / 2].to_vec().into(),
        width,
        height,
    };
    assert!(decode_png_for_ocr(&truncated).is_err());

    let wrong_width = CaptureImage {
        png_bytes: png_bytes.clone().into(),
        width: width + 1,
        height,
    };
    assert!(matches!(
        decode_png_for_ocr(&wrong_width),
        Err(NianovaError::InvalidInput(_))
    ));
    let wrong_height = CaptureImage {
        png_bytes: png_bytes.clone().into(),
        width,
        height: height + 1,
    };
    assert!(decode_png_for_ocr(&wrong_height).is_err());

    let zero_width = CaptureImage {
        png_bytes: png_bytes.into(),
        width: 0,
        height,
    };
    assert!(decode_png_for_ocr(&zero_width).is_err());
}
