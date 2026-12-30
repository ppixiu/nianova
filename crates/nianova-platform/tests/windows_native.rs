//! Native Win32 backend verification tests (hotkey lifecycle, autolaunch, tray, AppDirs, USN helpers).

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

use nianova_ext_sdk::{HotkeySpec, NianovaError};
use nianova_platform::{
    AppDirsBackend, AutoLaunchBackend, GlobalHotkeyBackend, PlatformAppDirs, TrayBackend,
    hotkey_spec_to_native,
};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegDeleteTreeW, RegGetValueW,
};

#[test]
fn global_hotkey_backend_register_replace_and_drop_cleanup() {
    let (tx1, rx1) = async_channel::unbounded();
    let (tx2, _rx2) = async_channel::unbounded();
    GlobalHotkeyBackend::set_event_handler(tx1);
    GlobalHotkeyBackend::set_event_handler(tx2);
    drop(rx1);

    // Uncommon modifier combos to avoid clashing with OS/desktop shortcuts.
    let spec_a = HotkeySpec::parse("Ctrl+Alt+Shift+F23").unwrap();
    let spec_b = HotkeySpec::parse("Ctrl+Alt+Shift+F24").unwrap();

    let dropped_id = {
        let backend = GlobalHotkeyBackend::new().expect("create hotkey window");
        let id_a = backend.register(&spec_a).expect("register F23 combo");
        assert_eq!(id_a, hotkey_spec_to_native(&spec_a).unwrap().id);
        // Duplicate register on same backend is idempotent.
        assert_eq!(backend.register(&spec_a).unwrap(), id_a);
        let id_b = backend.register(&spec_b).expect("register F24 combo");
        assert_ne!(id_a, id_b);

        // Unregister one explicitly; leave spec_a registered for Drop cleanup.
        backend.unregister(&spec_b).unwrap();

        // Creating a second backend on the same thread works independently.
        let second = GlobalHotkeyBackend::new().expect("create second hotkey window");
        assert!(second.register(&spec_b).is_ok());
        drop(second);
        drop(backend);
        id_a
    };

    // If Drop unregistered spec_a at the OS level, a fresh backend can register it again.
    let reuser = GlobalHotkeyBackend::new().expect("recreate hotkey backend");
    assert_eq!(reuser.register(&spec_a).unwrap(), dropped_id);
    reuser.unregister(&spec_a).unwrap();
}

struct RegCleanupGuard(String);

impl Drop for RegCleanupGuard {
    fn drop(&mut self) {
        let wide: Vec<u16> = OsString::from(&self.0)
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: deleting an isolated HKCU test key tree created by this test.
        unsafe {
            RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr());
        }
    }
}

fn read_registry_sz(subkey: &str, name: &str) -> Option<String> {
    let sub_w: Vec<u16> = OsString::from(subkey)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let name_w: Vec<u16> = OsString::from(name).encode_wide().chain(Some(0)).collect();
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: fixed stack buffer with its byte length passed to RegGetValueW.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub_w.as_ptr(),
            name_w.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return None;
    }
    let units = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(
        String::from_utf16_lossy(&buf[..units])
            .trim_end_matches('\0')
            .to_owned(),
    )
}

#[test]
fn auto_launch_backend_isolated_registry_lifecycle() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AutoLaunchBackend>();

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = format!(r"Software\NianovaTests\{}_{}", std::process::id(), nanos);
    let _cleanup = RegCleanupGuard(base.clone());
    let run_subkey = format!(r"{base}\Run");

    let exe = Path::new(r"C:\Program Files\Nianova Space Test\nianova-app.exe");
    let args = [
        "--background",
        "value with spaces",
        r#"say "hi" ok"#,
        r"C:\path with space\",
    ];
    let backend = AutoLaunchBackend::with_registry_subkey(
        run_subkey.clone(),
        "NianovaNativeTest",
        exe,
        &args,
    )
    .expect("construct isolated autolaunch backend");

    assert!(!backend.is_enabled().unwrap());
    backend
        .set_enabled(false)
        .expect("disable on missing key is Ok");

    backend.set_enabled(true).expect("enable autolaunch");
    assert!(backend.is_enabled().unwrap());

    let stored = read_registry_sz(&run_subkey, "NianovaNativeTest").expect("read stored Run value");
    assert_eq!(
        stored,
        r#""C:\Program Files\Nianova Space Test\nianova-app.exe" --background "value with spaces" "say \"hi\" ok" "C:\path with space\\""#
    );

    // Idempotent disable (including deleting a non-existent value).
    backend.set_enabled(false).expect("disable once");
    backend.set_enabled(false).expect("disable twice");
    assert!(!backend.is_enabled().unwrap());
    assert!(read_registry_sz(&run_subkey, "NianovaNativeTest").is_none());
}

#[test]
fn auto_launch_backend_rejects_invalid_inputs() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let subkey = format!(
        r"Software\NianovaTests\invalid_{}_{}\Run",
        std::process::id(),
        nanos
    );
    for bad_path in ["", r#"C:\bad"quote.exe"#, "C:\\bad\0nul.exe"] {
        let res = AutoLaunchBackend::with_registry_subkey(
            subkey.clone(),
            "Test",
            Path::new(bad_path),
            &[],
        );
        assert!(
            matches!(res, Err(NianovaError::InvalidInput(_))),
            "expected InvalidInput for {bad_path:?}, got {:?}",
            res.map(|_| ())
        );
    }
    let nul_arg = AutoLaunchBackend::with_registry_subkey(
        &subkey,
        "Test",
        Path::new(r"C:\ok.exe"),
        &["bad\0arg"],
    );
    assert!(matches!(nul_arg, Err(NianovaError::InvalidInput(_))));

    let blank_name =
        AutoLaunchBackend::with_registry_subkey(&subkey, "   ", Path::new(r"C:\ok.exe"), &[]);
    assert!(matches!(blank_name, Err(NianovaError::InvalidInput(_))));

    let bad_subkey =
        AutoLaunchBackend::with_registry_subkey("  ", "Test", Path::new(r"C:\ok.exe"), &[]);
    assert!(matches!(bad_subkey, Err(NianovaError::InvalidInput(_))));
}

#[test]
fn tray_from_rgba_validates_dimensions_before_shell_calls() {
    for (w, h, len) in [
        (0u32, 16u32, 0usize),
        (16, 0, 0),
        (16, 16, 16 * 16 * 4 - 4),
        (16, 16, 16 * 16 * 4 + 4),
        (u32::MAX, u32::MAX, 16),
    ] {
        let rgba = vec![0u8; len];
        let res = TrayBackend::from_rgba("bad", rgba, w, h);
        assert!(
            matches!(res, Err(NianovaError::InvalidInput(_))),
            "expected InvalidInput for {w}x{h} len={len}"
        );
    }

    let res = TrayBackend::from_png_bytes("bad png", b"not a valid png header");
    assert!(matches!(res, Err(NianovaError::InvalidInput(_))));
}

#[test]
fn tray_live_icon_tooltip_and_handlers() {
    let (tx_a, _rx_a) = async_channel::unbounded();
    let (tx_b, _rx_b) = async_channel::unbounded();
    TrayBackend::set_event_handler(tx_a);
    TrayBackend::set_event_handler(tx_b);

    TrayBackend::set_device_change_handler(Box::new(|| {}));
    TrayBackend::set_device_change_handler(Box::new(|| {}));

    let mut rgba = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16u8 {
        for x in 0..16u8 {
            rgba.extend_from_slice(&[x * 16, y * 16, 200, 255]);
        }
    }

    match TrayBackend::from_rgba("initial tip", rgba, 16, 16) {
        Ok(tray) => {
            assert!(tray.set_tooltip(&"a".repeat(300)).is_ok());
            // Boundary where code-unit 127 is the high surrogate of an emoji.
            let boundary_high_surrogate = format!("{}{}", "x".repeat(126), "🚀🚀🚀");
            assert!(tray.set_tooltip(&boundary_high_surrogate).is_ok());
            // Boundary where code-unit 127 is the low surrogate of an emoji (must keep pair).
            let boundary_low_surrogate = format!("{}{}", "y".repeat(125), "🚀🚀");
            assert!(tray.set_tooltip(&boundary_low_surrogate).is_ok());
            assert!(tray.set_tooltip("").is_ok());
            let _rect = tray.rect();
            drop(tray);

            // Round-trip through PNG constructor as well.
            let mut png_bytes = Vec::new();
            let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255]));
            image::DynamicImage::ImageRgba8(img)
                .write_to(
                    &mut std::io::Cursor::new(&mut png_bytes),
                    image::ImageFormat::Png,
                )
                .unwrap();
            let png_tray = TrayBackend::from_png_bytes("from png", &png_bytes)
                .expect("create tray from valid PNG on desktop");
            assert!(png_tray.set_tooltip("updated 🚀").is_ok());
            drop(png_tray);
            eprintln!("tray live icon test: Shell_NotifyIconW NIM_ADD and NIM_MODIFY exercised");
        }
        Err(err) => {
            eprintln!(
                "tray live icon test: Shell_NotifyIconW(NIM_ADD) unavailable in this session: {err}"
            );
        }
    }
}

#[test]
fn working_set_trim_respects_cooldown_and_reset() {
    use nianova_platform::{
        reset_working_set_trim_throttle, trim_current_process_working_set,
        trim_current_process_working_set_with_cooldown,
    };
    use std::time::Duration;

    reset_working_set_trim_throttle();
    assert!(trim_current_process_working_set_with_cooldown(
        Duration::from_secs(60)
    ));
    assert!(
        !trim_current_process_working_set_with_cooldown(Duration::from_secs(60)),
        "second trim inside cooldown must be throttled"
    );
    assert!(
        !trim_current_process_working_set(),
        "default 5s throttle shares the last trim timestamp"
    );
    assert!(
        trim_current_process_working_set_with_cooldown(Duration::ZERO),
        "zero cooldown always permits a trim"
    );

    reset_working_set_trim_throttle();
    assert!(
        trim_current_process_working_set(),
        "reset clears throttle so default trim succeeds again"
    );
    reset_working_set_trim_throttle();
}

#[test]
fn platform_app_dirs_paths_are_valid() {
    let dirs = PlatformAppDirs;
    let user = dirs.user_data_base_dir().expect("user_data_base_dir");
    assert!(
        user.is_absolute(),
        "user data dir must be absolute: {user:?}"
    );
    if let Some(env_local) = std::env::var_os("LOCALAPPDATA") {
        assert_eq!(user, PathBuf::from(env_local));
    }

    let machine = dirs.machine_data_base_dir().expect("machine_data_base_dir");
    assert!(machine.is_absolute());

    let roots = dirs.default_index_roots();
    assert!(
        !roots.is_empty(),
        "expected at least one existing index root"
    );
    for root in &roots {
        assert!(root.is_absolute(), "root must be absolute: {root:?}");
        assert!(root.is_dir(), "root must exist: {root:?}");
    }
    for i in 0..roots.len() {
        for j in (i + 1)..roots.len() {
            assert_ne!(
                roots[i].to_string_lossy().to_lowercase(),
                roots[j].to_string_lossy().to_lowercase(),
                "roots must be deduplicated"
            );
        }
    }
}

use std::fs;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use nianova_platform::{
    UsnUnavailableReason, UsnVolumeReader, UsnWakeEvent, WinDirEntry, read_dir_entries,
};

#[test]
fn usn_wake_event_manual_reset_and_cross_thread_wakeup() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<UsnWakeEvent>();

    let ev = UsnWakeEvent::new().expect("create wake event");
    assert!(
        !ev.wait(Some(Duration::from_millis(10))),
        "initially unsignaled"
    );
    ev.signal();
    assert!(
        ev.wait(Some(Duration::from_millis(0))),
        "signaled after signal"
    );
    assert!(
        ev.wait(Some(Duration::from_millis(0))),
        "manual-reset stays signaled until reset"
    );
    ev.reset();
    assert!(
        !ev.wait(Some(Duration::from_millis(10))),
        "unsignaled again after reset"
    );

    let shared = Arc::new(ev);
    let (tx, rx) = mpsc::channel();
    let waiter = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let woke = shared.wait(None);
            let _ = tx.send(woke);
        })
    };
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        rx.recv_timeout(Duration::from_millis(20)).is_err(),
        "waiter must still be blocked before signal"
    );
    shared.signal();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(true),
        "blocking wait(None) woken by cross-thread signal"
    );
    waiter.join().unwrap();
}

#[test]
fn usn_volume_reader_open_invalid_roots_map_to_io() {
    for bad in ["invalid", "", "C", "1:\\", r"C:\Windows", r"\\server\share"] {
        assert!(
            matches!(UsnVolumeReader::open(bad), Err(UsnUnavailableReason::Io(_))),
            "expected Io error for {bad:?}"
        );
    }
}

fn collect_entries(dir: &Path) -> std::io::Result<Vec<WinDirEntry>> {
    let mut out = Vec::new();
    read_dir_entries(dir, |entry| {
        out.push(entry);
        true
    })?;
    Ok(out)
}

#[test]
fn read_dir_entries_metadata_flags_and_fs_parity() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let normal_path = root.join("normal.txt");
    fs::write(&normal_path, vec![b'a'; 1234]).unwrap();
    let subdir_path = root.join("sub_dir");
    fs::create_dir(&subdir_path).unwrap();
    fs::write(subdir_path.join("nested.bin"), b"xyz").unwrap();
    let hidden_path = root.join("hidden_doc.txt");
    fs::write(&hidden_path, b"secret").unwrap();
    let hidden_wide: Vec<u16> = hidden_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: valid NUL-terminated path to a file created by this test.
    let ok = unsafe { SetFileAttributesW(hidden_wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) };
    assert_ne!(ok, 0, "mark hidden test file as hidden");

    let entries = collect_entries(root).expect("enumerate root");
    assert_eq!(entries.len(), 3, "no . or .. and exactly 3 entries");
    assert!(!entries.iter().any(|e| e.name == "." || e.name == ".."));

    for entry in &entries {
        let meta = fs::symlink_metadata(root.join(&entry.name)).unwrap();
        assert_eq!(entry.is_dir, meta.is_dir(), "is_dir for {}", entry.name);
        assert_eq!(
            entry.modified_ts,
            meta.modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            "modified_ts for {}",
            entry.name
        );
        assert_eq!(
            entry.created_ts,
            meta.created()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            "created_ts for {}",
            entry.name
        );
        if !entry.is_dir {
            assert_eq!(entry.size_bytes, meta.len(), "size for {}", entry.name);
        }
        assert!(!entry.is_reparse_point);
    }

    let normal = entries.iter().find(|e| e.name == "normal.txt").unwrap();
    assert_eq!(normal.size_bytes, 1234);
    assert!(!normal.is_hidden && !normal.is_system && !normal.is_dir);
    let sub = entries.iter().find(|e| e.name == "sub_dir").unwrap();
    assert!(sub.is_dir && !sub.is_hidden);
    let hidden = entries.iter().find(|e| e.name == "hidden_doc.txt").unwrap();
    assert!(hidden.is_hidden, "hidden attribute propagated");
}

#[test]
fn read_dir_entries_empty_missing_and_early_abort() {
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty");
    fs::create_dir(&empty).unwrap();
    let mut calls = 0usize;
    assert!(
        read_dir_entries(&empty, |_| {
            calls += 1;
            true
        })
        .is_ok()
    );
    assert_eq!(calls, 0, "empty directory yields zero callbacks");

    let missing_leaf = tmp.path().join("missing_leaf_dir");
    let missing_res = read_dir_entries(&missing_leaf, |_| true);
    assert!(
        missing_res.is_err(),
        "non-existent directory {missing_leaf:?} must return Err so engine.rs sets failed=true (walk_dir pending_rescan); got {missing_res:?}"
    );

    for i in 0..20 {
        fs::write(tmp.path().join(format!("file_{i:02}.txt")), b"x").unwrap();
    }
    let mut seen = 0usize;
    let res = read_dir_entries(tmp.path(), |_| {
        seen += 1;
        seen < 3
    });
    assert!(res.is_ok());
    assert_eq!(seen, 3, "callback false aborts enumeration immediately");
}

#[test]
fn read_dir_entries_long_path_over_260_chars() {
    let tmp = tempfile::tempdir().unwrap();
    let mut deep = tmp.path().to_path_buf();
    for i in 0..9 {
        deep.push(format!("segment_{i:02}_{}", "x".repeat(24)));
    }
    fs::create_dir_all(&deep).expect("create deep long directory chain");
    assert!(
        deep.to_string_lossy().len() > 260,
        "path must exceed 260 chars, got {}",
        deep.to_string_lossy().len()
    );
    fs::write(deep.join("leaf_in_deep_dir.txt"), b"deep-content").unwrap();

    let entries = collect_entries(&deep).expect("enumerate >260 char directory");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "leaf_in_deep_dir.txt");
    assert_eq!(entries[0].size_bytes, 12);

    // Forward slashes and trailing separator must also normalize cleanly.
    let slashed = format!("{}/", deep.to_string_lossy().replace('\\', "/"));
    let via_slash = collect_entries(Path::new(&slashed)).expect("enumerate with forward slashes");
    assert_eq!(via_slash.len(), 1);
    assert_eq!(via_slash[0].name, "leaf_in_deep_dir.txt");
}
