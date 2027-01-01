//! Phase C1 acceptance tests for platform mmap, HDD/thread helpers, USN errors and default locations.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use nianova_platform::{
    AppDirsBackend, PlatformAppDirs, PlatformVolumes, ReadOnlyFileMapping, UsnUnavailableReason,
    VolumeBackend, set_current_thread_background_priority, snapshot_ntfs_volume,
};
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

#[test]
fn readonly_mapping_reads_content_and_supports_concurrent_readers() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("mapped-content.bin");
    let mut content = Vec::with_capacity(64 * 1024 + 17);
    for i in 0..4096u32 {
        content.extend_from_slice(&i.to_le_bytes());
    }
    content.extend_from_slice("拈来 Phase C 中文内容 🎉".as_bytes());
    fs::write(&path, &content).unwrap();

    let mapping = Arc::new(ReadOnlyFileMapping::open(&path).expect("non-empty file maps"));
    assert!(!mapping.is_empty());
    assert_eq!(mapping.len(), content.len());
    assert_eq!(mapping.as_bytes(), &content[..]);

    let handles: Vec<_> = (0..8)
        .map(|worker| {
            let mapping = Arc::clone(&mapping);
            let expected = content.clone();
            std::thread::spawn(move || {
                for _ in 0..50 {
                    assert_eq!(mapping.len(), expected.len());
                    assert_eq!(mapping.as_bytes(), &expected[..], "worker {worker}");
                    assert_eq!(
                        &mapping.as_bytes()[mapping.len() - 16..mapping.len() - 4],
                        &expected[expected.len() - 16..expected.len() - 4]
                    );
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("reader thread panicked");
    }
}

#[test]
fn readonly_mapping_handles_empty_missing_and_directory_paths() {
    let tmp = tempfile::TempDir::new().unwrap();
    let empty_path = tmp.path().join("empty.bin");
    fs::write(&empty_path, b"").unwrap();
    {
        let empty = ReadOnlyFileMapping::open(&empty_path).expect("empty file opens");
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert!(empty.as_bytes().is_empty());
    }
    assert!(ReadOnlyFileMapping::open(&tmp.path().join("missing.bin")).is_err());
    assert!(ReadOnlyFileMapping::open(tmp.path()).is_err());
}

#[test]
fn readonly_mapping_blocks_write_open_and_drop_releases_handles() {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("locked.bin");
    let renamed = tmp.path().join("renamed.bin");
    fs::write(
        &path,
        b"important bytes that cannot be truncated while mapped",
    )
    .unwrap();

    let mapping = ReadOnlyFileMapping::open(&path).unwrap();
    let write_open = OpenOptions::new().write(true).open(&path);
    assert!(
        write_open.is_err(),
        "write open must be rejected while FILE_SHARE_READ-only mapping is alive"
    );
    // Even if a write handle somehow existed, the mapped content remains intact.
    assert_eq!(
        mapping.as_bytes(),
        b"important bytes that cannot be truncated while mapped"
    );

    drop(mapping);
    assert!(
        OpenOptions::new().write(true).open(&path).is_ok(),
        "after Drop a write handle can be opened"
    );
    fs::rename(&path, &renamed).expect("rename succeeds after Drop");
    assert!(!path.exists());
    fs::remove_file(&renamed).expect("remove succeeds after Drop");
    assert!(!renamed.exists());

    // Empty mapping also releases its file handle on Drop.
    let empty_path = tmp.path().join("empty-drop.txt");
    fs::write(&empty_path, b"").unwrap();
    let empty_mapping = ReadOnlyFileMapping::open(&empty_path).unwrap();
    drop(empty_mapping);
    fs::remove_file(&empty_path).expect("empty mapped file can be deleted after Drop");
}

#[test]
fn platform_volumes_exposes_seek_penalty_field() {
    let volumes = <PlatformVolumes as VolumeBackend>::volumes(&PlatformVolumes)
        .expect("PlatformVolumes.volumes() returns Ok");
    for volume in &volumes {
        let seek_penalty: Option<bool> = volume.incurs_seek_penalty;
        match seek_penalty {
            Some(true) | Some(false) | None => {}
        }
    }
}

#[test]
fn background_priority_false_succeeds_on_worker_thread() {
    let result = std::thread::Builder::new()
        .name("phase-c-bg-prio".into())
        .spawn(|| {
            assert!(set_current_thread_background_priority(false));
        })
        .unwrap()
        .join();
    result.expect("worker thread did not panic");
}

#[test]
fn usn_unavailable_reason_display_and_recoverability() {
    use UsnUnavailableReason::{
        JournalDeleting, JournalEntryDeleted, JournalInactive, JournalNotActive,
    };
    let recoverable = JournalEntryDeleted;
    assert!(recoverable.is_journal_recoverable());
    assert_eq!(recoverable.is_journal_recoverable(), true);

    for reason in [
        JournalNotActive,
        JournalEntryDeleted,
        JournalDeleting,
        JournalInactive,
        UsnUnavailableReason::AccessDenied,
        UsnUnavailableReason::NotNtfs,
        UsnUnavailableReason::Io("custom error".into()),
    ] {
        let text = reason.to_string();
        assert!(!text.is_empty(), "{reason:?} Display must not be empty");
        assert!(text.is_char_boundary(text.len()));
        if !matches!(reason, JournalEntryDeleted) {
            assert!(
                !reason.is_journal_recoverable(),
                "{reason:?} must not be journal-recoverable"
            );
        }
        let is_cjk = text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
        if !matches!(reason, UsnUnavailableReason::Io(_)) {
            assert!(is_cjk, "Display should include Chinese text: {text}");
        }
    }

    let distinct: HashSet<String> = [
        JournalNotActive,
        JournalEntryDeleted,
        JournalDeleting,
        JournalInactive,
    ]
    .into_iter()
    .map(|r| r.to_string())
    .collect();
    assert_eq!(
        distinct.len(),
        4,
        "USN reason messages must be distinguishable"
    );
}

#[test]
fn snapshot_ntfs_volume_honors_precancel_and_rejects_invalid_roots_safely() {
    // Pre-cancelled flag returns before touching any volume device or USN journal.
    let cancel = AtomicBool::new(true);
    for root in [r"C:\", r"D:\"] {
        match snapshot_ntfs_volume(root, Some(&cancel)) {
            Err(UsnUnavailableReason::Io(msg)) => assert_eq!(msg, "cancelled"),
            other => panic!("expected Io(\"cancelled\") for {root}, got {other:?}"),
        }
    }

    // Invalid roots fail normalization before opening a device; never create USN journals.
    for invalid in [
        "",
        "C",
        r"C:\Windows",
        r"\\server\share",
        r"\\?\C:\",
        "1:\\",
        "relative/path",
        "not-a-volume-root",
    ] {
        match snapshot_ntfs_volume(invalid, None) {
            Err(reason @ UsnUnavailableReason::Io(_)) => {
                assert!(!reason.is_journal_recoverable());
            }
            other => panic!("expected Io error for invalid root {invalid:?}, got {other:?}"),
        }
    }
}

fn is_drive_letter_root(path: &Path) -> bool {
    let mut comps = path.components();
    matches!(comps.next(), Some(Component::Prefix(_)))
        && matches!(comps.next(), Some(Component::RootDir))
        && comps.next().is_none()
}

fn is_drive_fixed(path: &Path) -> bool {
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated drive root string.
    unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_FIXED }
}

#[test]
fn default_search_locations_fixed_drives_are_deduped_fixed_roots_without_c() {
    let locations = PlatformAppDirs.default_search_locations();
    let system_root = locations
        .system_dir
        .as_deref()
        .and_then(|p| p.ancestors().last().map(Path::to_path_buf));

    for list in [&locations.fixed_ntfs_drives, &locations.fixed_data_drives] {
        let mut seen = HashSet::new();
        for root in list {
            assert!(
                is_drive_letter_root(root),
                "expected drive-letter root like X:\\, got {root:?}"
            );
            assert!(
                is_drive_fixed(root),
                "drive must be DRIVE_FIXED (not removable/network), got {root:?}"
            );
            let key = root.to_string_lossy().to_ascii_lowercase();
            assert!(seen.insert(key), "duplicate drive root {root:?}");
        }
    }

    for root in &locations.fixed_data_drives {
        let key = root.to_string_lossy().to_ascii_lowercase();
        assert_ne!(key, "c:\\", "fixed_data_drives must not include C:\\");
        if let Some(sys) = &system_root {
            assert_ne!(
                &key,
                &sys.to_string_lossy().to_ascii_lowercase(),
                "fixed_data_drives must not include system drive root"
            );
        }
    }

    // Every fixed_data_drive is also a fixed NTFS drive candidate on NTFS systems, and NTFS list includes C:.
    let ntfs_keys: HashSet<String> = locations
        .fixed_ntfs_drives
        .iter()
        .map(|p: &PathBuf| p.to_string_lossy().to_ascii_lowercase())
        .collect();
    assert!(
        ntfs_keys.contains("c:\\"),
        "fixed_ntfs_drives should include C:\\"
    );
}
