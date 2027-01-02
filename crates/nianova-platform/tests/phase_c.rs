//! Phase C1 acceptance tests for platform file mapping, thread priority and USN errors.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use nianova_platform::{
    ReadOnlyFileMapping, UsnUnavailableReason, set_current_thread_background_priority,
    snapshot_ntfs_volume,
};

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
