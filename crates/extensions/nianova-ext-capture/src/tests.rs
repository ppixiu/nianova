use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use nianova_core::{CMD_SEARCH_TOGGLE, CoreExtension, EventBus, ExtensionManager};
use nianova_ext_sdk::{
    EXT_API_VERSION, ExtensionHost, ExtensionKind, ExtensionManifest, FileCategory, FileChunkRead,
    FileEntry, FilePrefixRead, HostCapability, HostFileReader, HostScreenCapture, HotkeySpec,
    NianovaError, NianovaExtension, Permission, Result, ScreenFrame, ScreenMonitor, ScreenPoint,
    ScreenRect, ScreenSnapshot,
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
    });
    let once = decode(&compose_png(&snapshot, &editor).unwrap().png_bytes);
    assert_eq!(once.get_pixel(0, 0).0, [60, 60, 60, 255]);
    editor.push(Annotation::Mosaic {
        bounds: rect(0, 0, 8, 10),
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
    assert!(!editor.undo());
    assert!(!editor.redo());
    editor.push(Annotation::Rect {
        bounds: rect(-5, 8, 20, 10),
    });
    editor.push(Annotation::Arrow {
        start: point(20, 20),
        end: point(45, 20),
    });
    editor.push(Annotation::Brush {
        points: vec![point(2, 32), point(15, 32)],
    });
    editor.push(Annotation::Text {
        origin: point(49, 12),
        value: "Aa".into(),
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

fn manager(dir: &TempDir) -> ExtensionManager {
    let storage = SqliteAppStorage::open(AppDataPaths {
        mode: RunMode::Custom,
        scope: StorageScope::User,
        root: dir.path().to_owned(),
    })
    .unwrap();
    let mut manager = ExtensionManager::new(Arc::new(storage), EventBus::new());
    manager.set_screen_capture_backend(Arc::new(TestScreenCapture));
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
