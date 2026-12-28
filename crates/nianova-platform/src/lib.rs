//! Cross-platform trait abstractions and OS-specific implementations.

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

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod linux;

pub use autolaunch::AutoLaunchBackend;
pub use capture::{PlatformScreenCapture, ScreenCaptureBackend, desktop_monitor_layout};
pub use hotkey::{GlobalHotkeyBackend, hotkey_spec_to_native};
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
    FileOpsBackend, InstalledAppInfo, InstalledScope, PlatformWindowShim, SingleInstanceGuard,
    ThumbnailProvider, WindowCornerStyle, merge_app_discovery,
};
pub use tray::TrayBackend;
pub use types::{
    HotkeyEvent, LogicalRect, PhysRect, TrayEvent, TrayMouseButton, compute_cursor_popup_rect,
    compute_search_rects, compute_tray_popover_rect, dp_to_px, phys_to_logical,
};
pub use usn::{
    USN_REASON_BASIC_INFO_CHANGE, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME, UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnSnapshotRecord,
    UsnUnavailableReason, UsnVolumeEntry, parse_usn_record_v2_buffer, read_ntfs_usn_changes,
    snapshot_ntfs_volume, usn_record_to_event,
};
pub use volumes::{PlatformVolumes, VolumeBackend, VolumeDescriptor, VolumeIdentity, bind_root};

#[cfg(target_os = "windows")]
pub use windows::{
    WindowsAppDirs as PlatformAppDirs, WindowsClipboard as PlatformClipboard,
    WindowsFileOps as PlatformFileOps, WindowsThumbnailProvider as PlatformThumbnails,
    WindowsWindowShim as PlatformWindow, current_pid, is_dir_writable, query_installed_app_info,
    requires_elevation_for_dir, spawn_detached, spawn_elevated_detached,
    try_acquire_single_instance, wait_for_pid_exit,
};

#[cfg(target_os = "macos")]
pub use macos::{
    MacosAppDirs as PlatformAppDirs, MacosClipboard as PlatformClipboard,
    MacosFileOps as PlatformFileOps, MacosThumbnailProvider as PlatformThumbnails,
    MacosWindowShim as PlatformWindow, current_pid, is_dir_writable, query_installed_app_info,
    requires_elevation_for_dir, spawn_detached, spawn_elevated_detached,
    try_acquire_single_instance, wait_for_pid_exit,
};

#[cfg(target_os = "linux")]
pub use linux::{
    LinuxAppDirs as PlatformAppDirs, LinuxClipboard as PlatformClipboard,
    LinuxFileOps as PlatformFileOps, LinuxThumbnailProvider as PlatformThumbnails,
    LinuxWindowShim as PlatformWindow, current_pid, is_dir_writable, query_installed_app_info,
    requires_elevation_for_dir, spawn_detached, spawn_elevated_detached,
    try_acquire_single_instance, wait_for_pid_exit,
};

#[cfg(test)]
mod tests {
    use super::*;
    use global_hotkey::hotkey::{Code, Modifiers};
    use nianova_ext_sdk::{HotkeySpec, NianovaError};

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
        let alt_space = hotkey_spec_to_native(&HotkeySpec::parse("Alt+Space").unwrap()).unwrap();
        assert_eq!(alt_space.mods, Modifiers::ALT);
        assert_eq!(alt_space.key, Code::Space);

        let ctrl_shift_p =
            hotkey_spec_to_native(&HotkeySpec::parse("Ctrl+Shift+P").unwrap()).unwrap();
        assert_eq!(ctrl_shift_p.mods, Modifiers::CONTROL | Modifiers::SHIFT);
        assert_eq!(ctrl_shift_p.key, Code::KeyP);

        let alt_v = hotkey_spec_to_native(&HotkeySpec::parse("Alt+V").unwrap()).unwrap();
        assert_eq!(alt_v.mods, Modifiers::ALT);
        assert_eq!(alt_v.key, Code::KeyV);

        let return_key = hotkey_spec_to_native(&HotkeySpec::parse("Meta+Return").unwrap()).unwrap();
        assert_eq!(return_key.mods, Modifiers::META);
        assert_eq!(return_key.key, Code::Enter);

        let plus_key = hotkey_spec_to_native(&HotkeySpec {
            ctrl: false,
            alt: true,
            shift: false,
            meta: false,
            key: "Plus".into(),
        })
        .unwrap();
        assert_eq!(plus_key.mods, Modifiers::ALT);
        assert_eq!(plus_key.key, Code::Equal);

        let digit9 = hotkey_spec_to_native(&HotkeySpec::parse("Ctrl+9").unwrap()).unwrap();
        assert_eq!(digit9.mods, Modifiers::CONTROL);
        assert_eq!(digit9.key, Code::Digit9);

        let arrow_up = hotkey_spec_to_native(&HotkeySpec::parse("Shift+ArrowUp").unwrap()).unwrap();
        assert_eq!(arrow_up.mods, Modifiers::SHIFT);
        assert_eq!(arrow_up.key, Code::ArrowUp);

        for (raw, expected) in [
            ("ArrowDown", Code::ArrowDown),
            ("ArrowLeft", Code::ArrowLeft),
            ("ArrowRight", Code::ArrowRight),
        ] {
            let hk = hotkey_spec_to_native(&HotkeySpec {
                ctrl: false,
                alt: true,
                shift: false,
                meta: false,
                key: raw.into(),
            })
            .unwrap();
            assert_eq!(hk.key, expected);
        }

        let bad_key = HotkeySpec {
            ctrl: false,
            alt: true,
            shift: false,
            meta: false,
            key: "NoSuchKeyXYZ".into(),
        };
        assert!(matches!(
            hotkey_spec_to_native(&bad_key),
            Err(NianovaError::InvalidInput(_))
        ));

        let plus_injected = HotkeySpec {
            ctrl: false,
            alt: true,
            shift: false,
            meta: false,
            key: "A+B".into(),
        };
        assert!(matches!(
            hotkey_spec_to_native(&plus_injected),
            Err(NianovaError::InvalidInput(_))
        ));
    }

    #[cfg(target_os = "windows")]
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

    #[cfg(target_os = "windows")]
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

    #[cfg(target_os = "windows")]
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

    #[cfg(target_os = "windows")]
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

    #[cfg(target_os = "windows")]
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

    #[cfg(target_os = "windows")]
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

    #[cfg(target_os = "windows")]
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
