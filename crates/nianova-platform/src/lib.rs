//! Cross-platform trait abstractions and Windows platform implementations.

#[cfg(not(target_os = "windows"))]
compile_error!("nianova-platform targets Windows only");

pub mod autolaunch;
pub mod capture;
pub mod hotkey;
pub mod ipc;
pub mod ocr;
pub mod thumbnail;
pub mod traits;
pub mod tray;
pub mod types;
pub mod usn;
pub mod volumes;

pub mod windows;
pub use windows::NativeCaptureBorder;

pub use autolaunch::AutoLaunchBackend;
pub use capture::{PlatformScreenCapture, ScreenCaptureBackend, desktop_monitor_layout};
pub use hotkey::{GlobalHotkeyBackend, NativeHotkey, hotkey_spec_to_native};
pub use ipc::{
    PlatformIpcListener, PlatformIpcStream, build_pipe_sddl, current_user_sid_string,
    validate_pipe_name, validate_sid_string,
};
pub use ocr::{
    PlatformSystemOcr, PreparedOcrImage, SystemOcrBackend, clean_winrt_line_words,
    preprocess_ocr_image,
};
pub use traits::{
    AppDirsBackend, AppDiscoveryBatch, AppDiscoveryOptions, AppDiscoveryPath, AppDiscoverySource,
    AppLaunchTarget, BuiltinAppScope, ClipboardBackend, ClipboardListenerGuard, ClipboardPayload,
    ClipboardReadOutcome, DefaultSearchLocations, DiscoveredApp, DiscoveredAppTarget,
    FileOpsBackend, InstalledAppInfo, InstalledBrowser, InstalledScope, PlatformWindowShim,
    ShellLaunchSpec, SingleInstanceGuard, ThumbnailProvider, WindowCornerStyle,
    merge_app_discovery,
};
pub use tray::TrayBackend;
pub use types::{
    HotkeyEvent, LogicalRect, PhysRect, TrayEvent, TrayMouseButton, compute_cursor_popup_rect,
    compute_search_rects, compute_tray_popover_rect, dp_to_px, phys_to_logical,
};
pub use usn::{
    USN_REASON_BASIC_INFO_CHANGE, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME, UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnSnapshotRecord,
    UsnUnavailableReason, UsnVolumeEntry, UsnVolumeReader, UsnWaitOutcome, UsnWakeEvent,
    ensure_ntfs_usn_journal, parse_usn_record_v2_buffer, read_ntfs_usn_changes,
    snapshot_ntfs_volume, usn_record_to_event,
};
pub use volumes::{PlatformVolumes, VolumeBackend, VolumeDescriptor, VolumeIdentity, bind_root};

pub use windows::{
    ReadOnlyFileMapping, WinDirEntry, WindowsAppDirs as PlatformAppDirs,
    WindowsClipboard as PlatformClipboard, WindowsFileOps as PlatformFileOps,
    WindowsThumbnailProvider as PlatformThumbnails, WindowsWindowShim as PlatformWindow,
    current_pid, is_dir_writable, query_installed_app_info, read_dir_entries,
    requires_elevation_for_dir, reset_working_set_trim_throttle,
    set_current_thread_background_priority, spawn_detached, spawn_elevated_detached,
    trim_current_process_working_set, trim_current_process_working_set_with_cooldown,
    try_acquire_single_instance, wait_for_pid_exit,
};

#[cfg(test)]
mod tests {
    use super::*;
    use nianova_ext_sdk::{HotkeySpec, NianovaError};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, VK_DOWN, VK_LEFT, VK_OEM_PLUS, VK_RETURN,
        VK_RIGHT, VK_SPACE, VK_UP,
    };

    #[test]
    fn phys_rect_lerp_and_scaling() {
        let a = PhysRect {
            x: 100,
            y: 200,
            w: 400,
            h: 300,
        };
        let b = PhysRect {
            x: 200,
            y: 100,
            w: 800,
            h: 500,
        };
        assert_eq!(a.lerp(b, 0.0), a);
        assert_eq!(a.lerp(b, 1.0), b);
        assert_eq!(
            a.lerp(b, 0.5),
            PhysRect {
                x: 150,
                y: 150,
                w: 600,
                h: 400,
            }
        );

        assert_eq!(dp_to_px(100.0, 96), 100);
        assert_eq!(dp_to_px(100.0, 144), 150);
        assert_eq!(dp_to_px(100.0, 192), 200);
        assert_eq!(dp_to_px(100.0, 0), 100);

        let logical = phys_to_logical(
            PhysRect {
                x: 150,
                y: 300,
                w: 900,
                h: 600,
            },
            144,
        );
        assert_eq!(
            logical,
            LogicalRect {
                x: 100.0,
                y: 200.0,
                w: 600.0,
                h: 400.0,
            }
        );
        assert_eq!(
            phys_to_logical(a, 0),
            LogicalRect {
                x: 100.0,
                y: 200.0,
                w: 400.0,
                h: 300.0,
            }
        );
    }

    #[test]
    fn compute_search_rects_centers_and_clamps() {
        let work = PhysRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let (quick, full) = compute_search_rects(work, 96);
        assert_eq!(quick.w, 680);
        assert_eq!(quick.h, 420);
        assert_eq!(quick.x, (1920 - 680) / 2);
        assert_eq!(quick.y, (1040 - 420) / 2);

        assert_eq!(full.w, 1120);
        assert_eq!(full.h, 680);
        assert_eq!(full.x, (1920 - 1120) / 2);
        assert_eq!(full.y, (1040 - 680) / 2);

        // Smaller display should clamp cleanly without panicking.
        let small = PhysRect {
            x: 100,
            y: 50,
            w: 640,
            h: 400,
        };
        let (sq, sf) = compute_search_rects(small, 144);
        assert!(sq.w <= small.w - 32);
        assert!(sq.h <= small.h - 32);
        assert!(sq.y >= small.y + 16);
        assert!(sf.w <= small.w - 48);
        assert!(sf.h <= small.h - 48);
        assert!(sf.y >= small.y + 16);
    }

    #[test]
    fn compute_tray_popover_rect_bottom_taskbar_and_clamping() {
        let work = PhysRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        // Bottom taskbar icon near right edge: popover opens above and clamps horizontally.
        let icon = PhysRect {
            x: 1880,
            y: 1040,
            w: 32,
            h: 40,
        };
        let pop = compute_tray_popover_rect(Some(icon), work, 96, 300.0, 360.0);
        assert_eq!(pop.w, 300);
        assert_eq!(pop.h, 360);
        assert_eq!(pop.x, 1920 - 300 - 8);
        assert_eq!(pop.y, 1040 - 360 - 8);

        // Top taskbar icon near left edge: popover opens below and clamps to left margin.
        let top_icon = PhysRect {
            x: 10,
            y: 0,
            w: 24,
            h: 32,
        };
        let top_pop = compute_tray_popover_rect(Some(top_icon), work, 96, 300.0, 360.0);
        assert_eq!(top_pop.x, 8);
        assert_eq!(top_pop.y, 40);

        // Missing or empty rect falls back to bottom-right corner.
        let fallback = compute_tray_popover_rect(None, work, 96, 300.0, 360.0);
        assert_eq!(fallback.x, 1920 - 300 - 8);
        assert_eq!(fallback.y, 1040 - 360 - 8);
    }

    #[test]
    fn compute_cursor_popup_rect_anchors_near_cursor_and_retreats_from_edges() {
        let work = PhysRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };

        // Mid-screen: opens 8dp below-right of the cursor.
        let mid = compute_cursor_popup_rect(Some((400, 200)), work, 96, 540.0, 620.0);
        assert_eq!(mid.w, 540);
        assert_eq!(mid.h, 620);
        assert_eq!(mid.x, 408);
        assert_eq!(mid.y, 208);

        // Near bottom-right edge: flips left/above cursor and stays strictly inside work area.
        let edge = compute_cursor_popup_rect(Some((1880, 1000)), work, 96, 540.0, 620.0);
        assert_eq!(edge.w, 540);
        assert_eq!(edge.h, 620);
        assert!(edge.x >= work.x + 12 && edge.x + edge.w <= work.x + work.w - 12);
        assert!(edge.y >= work.y + 12 && edge.y + edge.h <= work.y + work.h - 12);
        assert_eq!(edge.x, 1880 - 540 - 8);
        assert_eq!(edge.y, 1000 - 620 - 8);

        // External 150% DPI monitor with negative virtual coordinates: exact physical scaling.
        let ext_work = PhysRect {
            x: -2560,
            y: 0,
            w: 2560,
            h: 1400,
        };
        let ext = compute_cursor_popup_rect(Some((-100, 1300)), ext_work, 144, 540.0, 620.0);
        assert_eq!(ext.w, 810);
        assert_eq!(ext.h, 930);
        assert!(ext.x >= ext_work.x + 18 && ext.x + ext.w <= ext_work.x + ext_work.w - 18);
        assert!(ext.y >= ext_work.y + 18 && ext.y + ext.h <= ext_work.y + ext_work.h - 18);
    }

    #[test]
    fn hotkey_spec_conversion_cases() {
        let spec_with = |key: &str| HotkeySpec {
            ctrl: false,
            alt: true,
            shift: false,
            meta: false,
            key: key.into(),
        };
        for (input, mods, vk) in [
            ("Alt+Space", MOD_ALT, VK_SPACE),
            ("Ctrl+Shift+P", MOD_CONTROL | MOD_SHIFT, u16::from(b'P')),
            ("Alt+V", MOD_ALT, u16::from(b'V')),
            ("Meta+Return", MOD_WIN, VK_RETURN),
            ("Ctrl+9", MOD_CONTROL, u16::from(b'9')),
            ("Alt+ArrowDown", MOD_ALT, VK_DOWN),
            ("Alt+ArrowLeft", MOD_ALT, VK_LEFT),
            ("Alt+ArrowRight", MOD_ALT, VK_RIGHT),
        ] {
            let hk = hotkey_spec_to_native(&HotkeySpec::parse(input).unwrap()).unwrap();
            assert_eq!(
                (hk.mods, hk.vk),
                (mods, u32::from(vk)),
                "mapping for {input}"
            );
        }

        for key in ["Plus", "="] {
            let hk = hotkey_spec_to_native(&spec_with(key)).unwrap();
            assert_eq!((hk.mods, hk.vk), (MOD_ALT, u32::from(VK_OEM_PLUS)));
        }

        for (long, short, vk) in [
            ("Shift+ArrowUp", "Shift+Up", VK_UP),
            ("Shift+ArrowDown", "Shift+Down", VK_DOWN),
            ("Shift+ArrowLeft", "Shift+Left", VK_LEFT),
            ("Shift+ArrowRight", "Shift+Right", VK_RIGHT),
        ] {
            let a = hotkey_spec_to_native(&HotkeySpec::parse(long).unwrap()).unwrap();
            let b = hotkey_spec_to_native(&HotkeySpec::parse(short).unwrap()).unwrap();
            assert_eq!(a, b, "{long} should equal {short}");
            assert_eq!((a.mods, a.vk), (MOD_SHIFT, u32::from(vk)));
        }

        let vk_of = |s: &str| {
            hotkey_spec_to_native(&HotkeySpec::parse(s).unwrap())
                .unwrap()
                .vk
        };
        assert_eq!((vk_of("F1"), vk_of("f24")), (0x70, 0x87));

        for ch in ['0', '9', 'a', 'z', 'A', 'Z'] {
            let hk = hotkey_spec_to_native(&HotkeySpec {
                ctrl: true,
                alt: false,
                shift: true,
                meta: true,
                key: ch.to_string(),
            })
            .unwrap();
            assert_eq!(hk.mods, MOD_CONTROL | MOD_SHIFT | MOD_WIN);
            assert_eq!(hk.vk, ch.to_ascii_uppercase() as u32);
        }

        for sample in [
            "Alt+Space",
            "Ctrl+Shift+P",
            "Meta+Return",
            "F1",
            "F24",
            "Plus",
            "=",
            "7",
            "q",
        ] {
            let parsed = HotkeySpec::parse(sample).unwrap();
            let a = hotkey_spec_to_native(&parsed).unwrap();
            assert_eq!(a.id, hotkey_spec_to_native(&parsed).unwrap().id);
            assert!((1..=0xBFFF).contains(&a.id), "id out of range: {}", a.id);
            assert_eq!(a.mods & !(MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN), 0);
        }

        for bad in [
            "",
            "   ",
            "A+B",
            "NoSuchKeyXYZ",
            "f0",
            "f01",
            "f25",
            "F-1",
            "f1x",
        ] {
            let res = hotkey_spec_to_native(&spec_with(bad));
            assert!(
                matches!(res, Err(NianovaError::InvalidInput(_))),
                "expected InvalidInput for {bad:?}, got {res:?}"
            );
        }
    }

    #[test]
    fn windows_rename_validation_and_tempdir_rename() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("original.txt");
        std::fs::write(&src, b"hello").unwrap();

        let ops = PlatformFileOps;
        for invalid in [
            "",
            "   ",
            ".",
            "..",
            "../escape.txt",
            "sub/file.txt",
            "sub\\file.txt",
            "C:evil.txt",
            "bad:name.txt",
            "bad*name.txt",
            "bad\nname.txt",
            "bad\0name.txt",
            "trailing.",
            "trailing ",
            "CON",
            "CON .txt",
            "CONIN$",
            "CONOUT$",
            "nul.txt",
            "COM1.log",
            "COM¹",
            "LPT³.txt",
            "lpt9",
        ] {
            let err = ops.rename_path(&src, invalid);
            assert!(
                matches!(err, Err(NianovaError::InvalidInput(_))),
                "expected InvalidInput for {invalid:?}, got {err:?}"
            );
        }

        // Valid name containing a space works on Windows.
        let dst = ops.rename_path(&src, "my renamed file.txt").unwrap();
        assert_eq!(dst, dir.path().join("my renamed file.txt"));
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"hello");
    }

    #[test]
    fn windows_rename_refuses_to_overwrite_existing_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("source.txt");
        let existing = dir.path().join("existing.txt");
        std::fs::write(&src, b"new content").unwrap();
        std::fs::write(&existing, b"original content").unwrap();

        let ops = PlatformFileOps;
        let err = ops.rename_path(&src, "existing.txt");
        assert!(
            matches!(err, Err(NianovaError::Conflict(_))),
            "expected Conflict when renaming onto existing file, got {err:?}"
        );
        assert!(src.exists());
        assert_eq!(std::fs::read(&src).unwrap(), b"new content");
        assert_eq!(std::fs::read(&existing).unwrap(), b"original content");
    }

    #[test]
    fn windows_move_to_trash_rejects_relative_and_drive_root() {
        let ops = PlatformFileOps;
        let rel_err = ops.move_to_trash(std::path::Path::new(r"relative\file.txt"));
        assert!(
            matches!(rel_err, Err(NianovaError::InvalidInput(_))),
            "expected InvalidInput for relative path, got {rel_err:?}"
        );

        let root_err = ops.move_to_trash(std::path::Path::new(r"C:\"));
        assert!(
            matches!(root_err, Err(NianovaError::InvalidInput(_))),
            "expected InvalidInput for drive root, got {root_err:?}"
        );
    }

    #[test]
    fn windows_single_instance_mutex_scopes_by_data_root() {
        let dir_a = tempfile::TempDir::new().unwrap();
        let dir_b = tempfile::TempDir::new().unwrap();

        let guard_a1 = try_acquire_single_instance(dir_a.path()).unwrap();
        assert!(guard_a1.is_some());

        // Same path (including case difference) collides.
        let dup = try_acquire_single_instance(dir_a.path()).unwrap();
        assert!(dup.is_none());

        let upper_a = std::path::PathBuf::from(dir_a.path().to_string_lossy().to_uppercase());
        let dup_upper = try_acquire_single_instance(&upper_a).unwrap();
        assert!(dup_upper.is_none());

        // Different data root acquires cleanly in parallel.
        let guard_b = try_acquire_single_instance(dir_b.path()).unwrap();
        assert!(guard_b.is_some());

        // Dropping releases the mutex so it can be reacquired.
        drop(guard_a1);
        let guard_a2 = try_acquire_single_instance(dir_a.path()).unwrap();
        assert!(guard_a2.is_some());
    }

    #[test]
    fn windows_process_and_writability_helpers() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(is_dir_writable(dir.path()));
        assert!(!is_dir_writable(&dir.path().join("missing")));
        assert!(wait_for_pid_exit(0, std::time::Duration::from_millis(50)).unwrap());
        assert!(current_pid() > 0);
        // Existing self PID must report timeout (not exited) on a short wait.
        assert!(!wait_for_pid_exit(current_pid(), std::time::Duration::from_millis(10)).unwrap());
    }

    #[test]
    fn windows_app_dirs_and_thumbnail_provider() {
        let dirs = PlatformAppDirs;
        let user_dir = dirs.user_data_base_dir();
        let machine_dir = dirs.machine_data_base_dir();
        assert!(user_dir.is_some(), "expected LOCALAPPDATA base dir");
        assert!(machine_dir.is_some(), "expected ProgramData base dir");

        let thumbs = PlatformThumbnails;
        assert!(
            thumbs
                .thumbnail_png(std::path::Path::new("nonexistent.mp4"), 128)
                .unwrap()
                .is_none()
        );

        let dir = tempfile::TempDir::new().unwrap();
        let img_path = dir.path().join("sample.png");
        let img = image::RgbaImage::from_pixel(200, 100, image::Rgba([30, 160, 120, 255]));
        img.save(&img_path).unwrap();

        let png_bytes = thumbs
            .thumbnail_png(&img_path, 64)
            .unwrap()
            .expect("expected PNG thumbnail bytes");
        let decoded = image::load_from_memory(&png_bytes).unwrap();
        assert!(decoded.width() > 0 && decoded.width() <= 64);
        assert!(decoded.height() > 0 && decoded.height() <= 64);
    }

    #[test]
    fn file_icon_png_returns_none_for_missing_path() {
        let thumbs = PlatformThumbnails;
        let missing = std::path::Path::new(r"C:\definitely-nonexistent-nianova-icon-target.exe");
        assert!(thumbs.file_icon_png(missing, 32).unwrap().is_none());
    }

    #[test]
    #[ignore = "requires a Windows desktop with Notepad and Shell icon extraction"]
    fn windows_file_icon_png_extracts_notepad_icon() {
        let notepad =
            std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("Windows SystemRoot"))
                .join("System32/notepad.exe");
        assert!(notepad.is_file(), "missing {}", notepad.display());
        let thumbs = PlatformThumbnails;
        let png_bytes = thumbs
            .file_icon_png(&notepad, 32)
            .unwrap()
            .expect("expected PNG icon bytes for notepad.exe");
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&png_bytes).unwrap();
        assert!(decoded.width() > 0 && decoded.width() <= 32);
        assert!(decoded.height() > 0 && decoded.height() <= 32);
    }
}
