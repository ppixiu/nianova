//! Native Win32 backend verification with isolated registry and filesystem fixtures.

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

use nianova_ext_sdk::NianovaError;
use nianova_platform::{AutoLaunchBackend, TrayBackend};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegDeleteTreeW, RegGetValueW,
};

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
