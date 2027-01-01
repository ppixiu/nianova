//! Platform-neutral NTFS USN Change Journal / MFT enumeration types and record parser.

use std::fmt;
use std::sync::atomic::AtomicBool;

/// Win32 `USN_REASON_FILE_CREATE` (`0x0000_0100`).
pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
/// Win32 `USN_REASON_FILE_DELETE` (`0x0000_0200`).
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
/// Win32 `USN_REASON_RENAME_NEW_NAME` (`0x0000_2000`).
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
/// Win32 `USN_REASON_BASIC_INFO_CHANGE` (`0x0000_8000`).
pub const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

const USN_RECORD_V2_HEADER_LEN: usize = 60;

const SNAPSHOT_FLAG_DIR: u8 = 1 << 0;
const SNAPSHOT_FLAG_HIDDEN: u8 = 1 << 1;
const SNAPSHOT_FLAG_SYSTEM: u8 = 1 << 2;

/// Single file or directory entry returned from NTFS MFT/USN enumeration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnVolumeEntry {
    pub frn: u64,
    pub parent_frn: u64,
    pub name: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub is_system: bool,
}

/// Persistent cursor identifying a position in a volume's USN Change Journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnJournalCursor {
    pub journal_id: u64,
    pub next_usn: i64,
}

/// Compact metadata record for one MFT entry referencing a span in [`UsnSnapshot`]'s pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsnSnapshotRecord {
    pub frn: u64,
    pub parent_frn: u64,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u8,
}

impl UsnSnapshotRecord {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.flags & SNAPSHOT_FLAG_DIR) != 0
    }

    #[inline]
    pub fn is_hidden(&self) -> bool {
        (self.flags & SNAPSHOT_FLAG_HIDDEN) != 0
    }

    #[inline]
    pub fn is_system(&self) -> bool {
        (self.flags & SNAPSHOT_FLAG_SYSTEM) != 0
    }
}

/// Full MFT enumeration snapshot for an NTFS volume paired with its journal cursor.
///
/// Names are packed into one contiguous UTF-8 pool to avoid per-entry heap allocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnSnapshot {
    pub volume_root: String,
    pub cursor: UsnJournalCursor,
    pool: String,
    records: Vec<UsnSnapshotRecord>,
}

impl UsnSnapshot {
    /// Creates an empty snapshot for `volume_root` with journal `cursor`.
    pub fn new(volume_root: String, cursor: UsnJournalCursor) -> Self {
        Self {
            volume_root,
            cursor,
            pool: String::new(),
            records: Vec::new(),
        }
    }

    /// Builds a flat snapshot from owned [`UsnVolumeEntry`] values.
    pub fn from_entries(
        volume_root: String,
        cursor: UsnJournalCursor,
        entries: Vec<UsnVolumeEntry>,
    ) -> Self {
        let name_bytes: usize = entries.iter().map(|e| e.name.len()).sum();
        let mut snapshot = Self::new(volume_root, cursor);
        snapshot.pool.reserve(name_bytes);
        snapshot.records.reserve(entries.len());
        for entry in entries {
            snapshot.push_entry(entry);
        }
        snapshot
    }

    /// Appends a raw entry without materializing an intermediate [`UsnVolumeEntry`].
    pub fn push_raw(
        &mut self,
        frn: u64,
        parent_frn: u64,
        name: &str,
        is_dir: bool,
        is_hidden: bool,
        is_system: bool,
    ) {
        let mut flags = 0u8;
        if is_dir {
            flags |= SNAPSHOT_FLAG_DIR;
        }
        if is_hidden {
            flags |= SNAPSHOT_FLAG_HIDDEN;
        }
        if is_system {
            flags |= SNAPSHOT_FLAG_SYSTEM;
        }
        self.push_span(frn, parent_frn, name, flags);
    }

    /// Appends an owned [`UsnVolumeEntry`] into the flat pool.
    pub fn push_entry(&mut self, entry: UsnVolumeEntry) {
        self.push_raw(
            entry.frn,
            entry.parent_frn,
            &entry.name,
            entry.is_dir,
            entry.is_hidden,
            entry.is_system,
        );
    }

    /// Returns the number of records in the snapshot.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Returns `true` if the snapshot contains no records.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Returns the slice of compact records.
    pub fn records(&self) -> &[UsnSnapshotRecord] {
        &self.records
    }

    /// Borrows the name of `rec` from the contiguous string pool.
    pub fn record_name(&self, rec: &UsnSnapshotRecord) -> &str {
        let start = rec.name_off as usize;
        &self.pool[start..start + rec.name_len as usize]
    }

    /// Shrinks pool and record vector capacity to match current lengths.
    pub fn shrink_to_fit(&mut self) {
        self.pool.shrink_to_fit();
        self.records.shrink_to_fit();
    }

    fn push_span(&mut self, frn: u64, parent_frn: u64, name: &str, flags: u8) {
        let mut byte_len = name.len().min(u16::MAX as usize);
        while !name.is_char_boundary(byte_len) {
            byte_len -= 1;
        }
        let Ok(off) = u32::try_from(self.pool.len()) else {
            return;
        };
        if off.checked_add(byte_len as u32).is_none() {
            return;
        }
        self.pool.push_str(&name[..byte_len]);
        self.records.push(UsnSnapshotRecord {
            frn,
            parent_frn,
            name_off: off,
            name_len: byte_len as u16,
            flags,
        });
    }

    pub(crate) fn push_utf16(&mut self, frn: u64, parent_frn: u64, utf16: &[u16], attrs: u32) {
        let mut flags = 0u8;
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            flags |= SNAPSHOT_FLAG_DIR;
        }
        if (attrs & FILE_ATTRIBUTE_HIDDEN) != 0 {
            flags |= SNAPSHOT_FLAG_HIDDEN;
        }
        if (attrs & FILE_ATTRIBUTE_SYSTEM) != 0 {
            flags |= SNAPSHOT_FLAG_SYSTEM;
        }

        let Ok(off) = u32::try_from(self.pool.len()) else {
            return;
        };
        let start = self.pool.len();
        for unit in std::char::decode_utf16(utf16.iter().copied()) {
            let ch = unit.unwrap_or(char::REPLACEMENT_CHARACTER);
            self.pool.push(ch);
        }
        let mut byte_len = self.pool.len() - start;
        if byte_len > u16::MAX as usize {
            let mut end = start + u16::MAX as usize;
            while !self.pool.is_char_boundary(end) {
                end -= 1;
            }
            self.pool.truncate(end);
            byte_len = end - start;
        }
        if off.checked_add(byte_len as u32).is_none() {
            self.pool.truncate(start);
            return;
        }
        self.records.push(UsnSnapshotRecord {
            frn,
            parent_frn,
            name_off: off,
            name_len: byte_len as u16,
            flags,
        });
    }
}

/// Decodes packed `USN_RECORD_V2` records from an ioctl output buffer directly into
/// `snapshot`, reusing `utf16_buf` so per-record heap allocations are avoided.
///
/// Returns `Some(next_cursor)` only when the entire buffer parsed cleanly, matching
/// [`parse_usn_record_v2_buffer`] cursor semantics.
pub(crate) fn append_usn_buffer_to_snapshot(
    buf: &[u8],
    snapshot: &mut UsnSnapshot,
    utf16_buf: &mut Vec<u16>,
) -> Option<i64> {
    if buf.len() < 8 {
        return None;
    }
    let next_cursor = i64::from_le_bytes(buf[0..8].try_into().expect("8-byte slice"));
    let mut offset = 8usize;

    while offset < buf.len() {
        let header_end = offset.checked_add(USN_RECORD_V2_HEADER_LEN)?;
        if header_end > buf.len() {
            return None;
        }
        let rec = &buf[offset..header_end];
        let record_len = u32::from_le_bytes(rec[0..4].try_into().expect("4-byte slice")) as usize;
        if record_len < USN_RECORD_V2_HEADER_LEN {
            return None;
        }
        let record_end = offset.checked_add(record_len)?;
        if record_end > buf.len() {
            return None;
        }

        let major_version = u16::from_le_bytes(rec[4..6].try_into().expect("2-byte slice"));
        if major_version == 2 {
            let name_len =
                u16::from_le_bytes(rec[56..58].try_into().expect("2-byte slice")) as usize;
            if name_len != 0 {
                let name_offset =
                    u16::from_le_bytes(rec[58..60].try_into().expect("2-byte slice")) as usize;
                let name_end_rel = name_offset.checked_add(name_len)?;
                if name_offset < USN_RECORD_V2_HEADER_LEN
                    || !name_len.is_multiple_of(2)
                    || name_end_rel > record_len
                {
                    return None;
                }
                let attrs = u32::from_le_bytes(rec[52..56].try_into().expect("4-byte slice"));
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
                    let frn = u64::from_le_bytes(rec[8..16].try_into().expect("8-byte slice"));
                    let parent_frn =
                        u64::from_le_bytes(rec[16..24].try_into().expect("8-byte slice"));
                    let name_start = offset + name_offset;
                    let name_end = offset + name_end_rel;
                    let name_bytes = &buf[name_start..name_end];
                    utf16_buf.clear();
                    utf16_buf.extend(
                        name_bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&pair| u16::from_le_bytes(pair)),
                    );
                    snapshot.push_utf16(frn, parent_frn, utf16_buf, attrs);
                }
            }
        }

        offset = record_end;
    }

    Some(next_cursor)
}

/// Normalized incremental change event decoded from a USN journal record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsnRecordEvent {
    Create(UsnVolumeEntry),
    CreatedAt(UsnVolumeEntry, u64),
    Delete {
        frn: u64,
    },
    Rename {
        frn: u64,
        parent_frn: u64,
        name: String,
        is_dir: bool,
        is_hidden: bool,
        is_system: bool,
    },
    BasicInfoChange(UsnVolumeEntry),
}

/// Reason why NTFS USN/MFT access is unavailable for a volume or platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsnUnavailableReason {
    AccessDenied,
    NotNtfs,
    JournalInactive,
    /// `ERROR_JOURNAL_NOT_ACTIVE`: the volume has no active USN journal (can be created).
    JournalNotActive,
    /// `ERROR_JOURNAL_ENTRY_DELETED`: cursor was wrapped/overtaken by journal rotation;
    /// recoverable by rebuilding the MFT snapshot in place.
    JournalEntryDeleted,
    /// `ERROR_JOURNAL_DELETE_IN_PROGRESS`: a journal deletion is currently underway.
    JournalDeleting,
    UnsupportedPlatform,
    Io(String),
}

impl UsnUnavailableReason {
    /// Returns `true` when an in-place snapshot rebuild can recover from this condition.
    pub fn is_journal_recoverable(&self) -> bool {
        matches!(self, Self::JournalEntryDeleted)
    }
}

impl fmt::Display for UsnUnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied => {
                write!(f, "access denied opening NTFS volume (访问 NTFS 卷被拒绝)")
            }
            Self::NotNtfs => write!(f, "volume filesystem is not NTFS (卷文件系统不是 NTFS)"),
            Self::JournalInactive => write!(
                f,
                "NTFS USN journal is inactive or was reset (USN 日志未激活或已被重置)"
            ),
            Self::JournalNotActive => write!(
                f,
                "NTFS USN journal is not active (USN 日志未激活，可尝试自动创建)"
            ),
            Self::JournalEntryDeleted => write!(
                f,
                "NTFS USN journal entry deleted or cursor wrapped (USN 游标已过期，可原地重建快照恢复)"
            ),
            Self::JournalDeleting => {
                write!(f, "NTFS USN journal is being deleted (USN 日志正在删除中)")
            }
            Self::UnsupportedPlatform => write!(
                f,
                "NTFS USN journal is not supported on this platform (当前平台不支持 NTFS USN 日志)"
            ),
            Self::Io(msg) => write!(f, "NTFS USN I/O error: {msg}"),
        }
    }
}

impl std::error::Error for UsnUnavailableReason {}

/// Parses an `FSCTL_ENUM_USN_DATA` or `FSCTL_READ_USN_JOURNAL` output buffer.
///
/// The buffer starts with an 8-byte little-endian cursor header (`i64`), followed by packed
/// `USN_RECORD_V2` records. Bounds are checked strictly so truncated or corrupt trailing bytes
/// stop parsing safely without panicking and return `None` as the cursor so callers never advance
/// past unparsed records. Empty-name records and reparse points (`FILE_ATTRIBUTE_REPARSE_POINT`)
/// are skipped to avoid invalid names and duplicating junctions/symlinks.
pub fn parse_usn_record_v2_buffer(buf: &[u8]) -> (Option<i64>, Vec<(u32, UsnVolumeEntry)>) {
    let (next, records) = parse_usn_records(buf);
    (
        next,
        records
            .into_iter()
            .map(|(reason, entry, _)| (reason, entry))
            .collect(),
    )
}

type TimestampedUsnRecord = (u32, UsnVolumeEntry, Option<u64>);

pub(crate) fn parse_usn_records(buf: &[u8]) -> (Option<i64>, Vec<TimestampedUsnRecord>) {
    if buf.len() < 8 {
        return (None, Vec::new());
    }
    let next_cursor = i64::from_le_bytes(buf[0..8].try_into().expect("8-byte slice"));
    let mut offset = 8usize;
    let mut records = Vec::new();

    while offset < buf.len() {
        let Some(header_end) = offset.checked_add(USN_RECORD_V2_HEADER_LEN) else {
            return (None, records);
        };
        if header_end > buf.len() {
            return (None, records);
        }
        let rec = &buf[offset..header_end];
        let record_len = u32::from_le_bytes(rec[0..4].try_into().expect("4-byte slice")) as usize;
        if record_len < USN_RECORD_V2_HEADER_LEN {
            return (None, records);
        }
        let Some(record_end) = offset.checked_add(record_len) else {
            return (None, records);
        };
        if record_end > buf.len() {
            return (None, records);
        }

        let major_version = u16::from_le_bytes(rec[4..6].try_into().expect("2-byte slice"));
        if major_version == 2 {
            let frn = u64::from_le_bytes(rec[8..16].try_into().expect("8-byte slice"));
            let parent_frn = u64::from_le_bytes(rec[16..24].try_into().expect("8-byte slice"));
            let reason = u32::from_le_bytes(rec[40..44].try_into().expect("4-byte slice"));
            let attrs = u32::from_le_bytes(rec[52..56].try_into().expect("4-byte slice"));
            let name_len =
                u16::from_le_bytes(rec[56..58].try_into().expect("2-byte slice")) as usize;
            let name_offset =
                u16::from_le_bytes(rec[58..60].try_into().expect("2-byte slice")) as usize;

            if name_len == 0 {
                offset = record_end;
                continue;
            }
            let Some(name_end_rel) = name_offset.checked_add(name_len) else {
                return (None, records);
            };
            if name_offset < USN_RECORD_V2_HEADER_LEN
                || !name_len.is_multiple_of(2)
                || name_end_rel > record_len
            {
                return (None, records);
            }
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
            if !is_reparse {
                let name_start = offset + name_offset;
                let name_end = offset + name_end_rel;
                let name_bytes = &buf[name_start..name_end];
                let utf16: Vec<u16> = name_bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&pair| u16::from_le_bytes(pair))
                    .collect();
                let entry = UsnVolumeEntry {
                    frn,
                    parent_frn,
                    name: String::from_utf16_lossy(&utf16),
                    is_dir: (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0,
                    is_hidden: (attrs & FILE_ATTRIBUTE_HIDDEN) != 0,
                    is_system: (attrs & FILE_ATTRIBUTE_SYSTEM) != 0,
                };
                let timestamp = u64::from_le_bytes(rec[32..40].try_into().expect("8-byte slice"));
                let created = timestamp
                    .checked_sub(116_444_736_000_000_000)
                    .map(|ticks| ticks / 10_000_000)
                    .filter(|ts| *ts > 0);
                records.push((reason, entry, created));
            }
        }

        offset = record_end;
    }

    (Some(next_cursor), records)
}

/// Converts a raw `(reason, entry)` pair into a normalized [`UsnRecordEvent`].
///
/// Precedence ensures delete wins over create when both flags are set on a transient file.
pub fn usn_record_to_event(reason: u32, entry: UsnVolumeEntry) -> Option<UsnRecordEvent> {
    if (reason & USN_REASON_FILE_DELETE) != 0 {
        Some(UsnRecordEvent::Delete { frn: entry.frn })
    } else if (reason & USN_REASON_RENAME_NEW_NAME) != 0 {
        Some(UsnRecordEvent::Rename {
            frn: entry.frn,
            parent_frn: entry.parent_frn,
            name: entry.name,
            is_dir: entry.is_dir,
            is_hidden: entry.is_hidden,
            is_system: entry.is_system,
        })
    } else if (reason & USN_REASON_FILE_CREATE) != 0 {
        Some(UsnRecordEvent::Create(entry))
    } else if (reason & USN_REASON_BASIC_INFO_CHANGE) != 0 {
        Some(UsnRecordEvent::BasicInfoChange(entry))
    } else {
        None
    }
}

pub use crate::windows::usn::{UsnVolumeReader, UsnWaitOutcome, UsnWakeEvent};

/// Ensures an active USN journal exists on the NTFS volume `volume_root` (requires admin).
pub fn ensure_ntfs_usn_journal(volume_root: &str) -> std::result::Result<(), UsnUnavailableReason> {
    crate::windows::usn::ensure_ntfs_usn_journal(volume_root)
}

/// Enumerates all non-reparse MFT entries on an NTFS volume and captures the journal cursor.
///
/// When `cancel` is provided and becomes `true` (including while an overlapped ioctl is
/// pending on a suspended/spinning HDD), enumeration cancels and drains I/O safely with
/// `Err(UsnUnavailableReason::Io("cancelled".into()))`.
pub fn snapshot_ntfs_volume(
    volume_root: &str,
    cancel: Option<&AtomicBool>,
) -> std::result::Result<UsnSnapshot, UsnUnavailableReason> {
    crate::windows::usn::snapshot_ntfs_volume(volume_root, cancel)
}

/// Performs a non-blocking poll of USN journal changes after `cursor`.
pub fn read_ntfs_usn_changes(
    volume_root: &str,
    cursor: &UsnJournalCursor,
    reason_mask: u32,
) -> std::result::Result<(UsnJournalCursor, Vec<UsnRecordEvent>), UsnUnavailableReason> {
    crate::windows::usn::read_ntfs_usn_changes(volume_root, cursor, reason_mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_record_v2(
        major: u16,
        frn: u64,
        parent_frn: u64,
        reason: u32,
        attrs: u32,
        name: &str,
    ) -> Vec<u8> {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        let name_len = name_utf16.len() * 2;
        let name_offset = USN_RECORD_V2_HEADER_LEN;
        let unaligned_len = name_offset + name_len;
        // Align record length to 8 bytes, matching Windows USN buffer padding.
        let record_len = unaligned_len.div_ceil(8) * 8;

        let mut rec = vec![0u8; record_len];
        rec[0..4].copy_from_slice(&(record_len as u32).to_le_bytes());
        rec[4..6].copy_from_slice(&major.to_le_bytes());
        rec[6..8].copy_from_slice(&0u16.to_le_bytes());
        rec[8..16].copy_from_slice(&frn.to_le_bytes());
        rec[16..24].copy_from_slice(&parent_frn.to_le_bytes());
        rec[40..44].copy_from_slice(&reason.to_le_bytes());
        rec[52..56].copy_from_slice(&attrs.to_le_bytes());
        rec[56..58].copy_from_slice(&(name_len as u16).to_le_bytes());
        rec[58..60].copy_from_slice(&(name_offset as u16).to_le_bytes());

        for (idx, code_unit) in name_utf16.iter().enumerate() {
            let off = name_offset + idx * 2;
            rec[off..off + 2].copy_from_slice(&code_unit.to_le_bytes());
        }
        rec
    }

    #[test]
    fn parse_usn_buffer_decodes_ascii_cjk_flags_and_skips_reparse_and_v3() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&42_000i64.to_le_bytes());
        buf.extend_from_slice(&encode_record_v2(
            2,
            101,
            5,
            USN_REASON_FILE_CREATE,
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN,
            "MyFolder",
        ));
        buf.extend_from_slice(&encode_record_v2(
            2,
            202,
            101,
            USN_REASON_RENAME_NEW_NAME,
            FILE_ATTRIBUTE_SYSTEM,
            "示例文档.txt",
        ));
        buf.extend_from_slice(&encode_record_v2(
            2,
            303,
            5,
            USN_REASON_FILE_CREATE,
            FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY,
            "junction",
        ));
        buf.extend_from_slice(&encode_record_v2(
            3,
            404,
            5,
            USN_REASON_FILE_CREATE,
            0,
            "ignored-v3",
        ));

        let (next_usn, records) = parse_usn_record_v2_buffer(&buf);
        assert_eq!(next_usn, Some(42_000));
        assert_eq!(records.len(), 2);
        assert_eq!(
            records[0],
            (
                USN_REASON_FILE_CREATE,
                UsnVolumeEntry {
                    frn: 101,
                    parent_frn: 5,
                    name: "MyFolder".into(),
                    is_dir: true,
                    is_hidden: true,
                    is_system: false,
                }
            )
        );
        assert_eq!(
            records[1],
            (
                USN_REASON_RENAME_NEW_NAME,
                UsnVolumeEntry {
                    frn: 202,
                    parent_frn: 101,
                    name: "示例文档.txt".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: true,
                }
            )
        );
    }

    #[test]
    fn parse_usn_buffer_handles_truncated_and_corrupt_tail_safely() {
        assert_eq!(parse_usn_record_v2_buffer(&[]), (None, Vec::new()));
        assert_eq!(parse_usn_record_v2_buffer(&[1, 2, 3]), (None, Vec::new()));

        let mut buf = Vec::new();
        buf.extend_from_slice(&99i64.to_le_bytes());
        let valid = encode_record_v2(2, 7, 5, USN_REASON_FILE_CREATE, 0, "ok.rs");
        buf.extend_from_slice(&valid);
        let trailing = encode_record_v2(2, 8, 5, USN_REASON_FILE_DELETE, 0, "truncated.rs");
        buf.extend_from_slice(&trailing[..trailing.len() - 4]);

        let (cursor, records) = parse_usn_record_v2_buffer(&buf);
        assert_eq!(cursor, None);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.name, "ok.rs");

        // RecordLength smaller than header must terminate without looping and yield no cursor.
        let mut bad_len = Vec::new();
        bad_len.extend_from_slice(&123i64.to_le_bytes());
        bad_len.extend_from_slice(&[0u8; 64]);
        let (cursor, records) = parse_usn_record_v2_buffer(&bad_len);
        assert_eq!(cursor, None);
        assert!(records.is_empty());

        // Odd UTF-16 name byte length is treated as corrupt and yields no cursor.
        let mut odd_name = Vec::new();
        odd_name.extend_from_slice(&5i64.to_le_bytes());
        let mut rec = encode_record_v2(2, 9, 5, USN_REASON_FILE_CREATE, 0, "ab");
        rec[56..58].copy_from_slice(&3u16.to_le_bytes());
        odd_name.extend_from_slice(&rec);
        let (cursor, records) = parse_usn_record_v2_buffer(&odd_name);
        assert_eq!(cursor, None);
        assert!(records.is_empty());

        // Empty filename record is skipped while keeping the cursor intact.
        let mut empty_name = Vec::new();
        empty_name.extend_from_slice(&77i64.to_le_bytes());
        empty_name.extend_from_slice(&encode_record_v2(2, 10, 5, USN_REASON_FILE_CREATE, 0, ""));
        empty_name.extend_from_slice(&encode_record_v2(
            2,
            11,
            5,
            USN_REASON_FILE_CREATE,
            0,
            "kept.txt",
        ));
        let (cursor, records) = parse_usn_record_v2_buffer(&empty_name);
        assert_eq!(cursor, Some(77));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].1.name, "kept.txt");
    }

    #[test]
    fn usn_record_to_event_precedence() {
        let entry = UsnVolumeEntry {
            frn: 55,
            parent_frn: 5,
            name: "temp.tmp".into(),
            is_dir: false,
            is_hidden: false,
            is_system: false,
        };
        assert_eq!(
            usn_record_to_event(
                USN_REASON_FILE_CREATE | USN_REASON_FILE_DELETE,
                entry.clone()
            ),
            Some(UsnRecordEvent::Delete { frn: 55 })
        );
        assert_eq!(
            usn_record_to_event(USN_REASON_RENAME_NEW_NAME, entry.clone()),
            Some(UsnRecordEvent::Rename {
                frn: 55,
                parent_frn: 5,
                name: "temp.tmp".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false,
            })
        );
        assert_eq!(
            usn_record_to_event(USN_REASON_FILE_CREATE, entry.clone()),
            Some(UsnRecordEvent::Create(entry.clone()))
        );
        assert_eq!(
            usn_record_to_event(USN_REASON_BASIC_INFO_CHANGE, entry.clone()),
            Some(UsnRecordEvent::BasicInfoChange(entry))
        );
    }
}

#[cfg(test)]
mod phase_m1_flat_snapshot_tests {
    use super::*;

    fn encode_usn_record(
        major: u16,
        frn: u64,
        parent_frn: u64,
        units: &[u16],
        attrs: u32,
    ) -> Vec<u8> {
        let name_bytes = units.len() * 2;
        let record_len = (USN_RECORD_V2_HEADER_LEN + name_bytes + 7) & !7;
        let mut rec = vec![0u8; record_len];
        rec[0..4].copy_from_slice(&(record_len as u32).to_le_bytes());
        rec[4..6].copy_from_slice(&major.to_le_bytes());
        rec[8..16].copy_from_slice(&frn.to_le_bytes());
        rec[16..24].copy_from_slice(&parent_frn.to_le_bytes());
        rec[40..44].copy_from_slice(&USN_REASON_FILE_CREATE.to_le_bytes());
        rec[52..56].copy_from_slice(&attrs.to_le_bytes());
        let name_len = (units.len() * 2) as u16;
        rec[56..58].copy_from_slice(&name_len.to_le_bytes());
        rec[58..60].copy_from_slice(&(USN_RECORD_V2_HEADER_LEN as u16).to_le_bytes());
        for (i, unit) in units.iter().enumerate() {
            let start = USN_RECORD_V2_HEADER_LEN + i * 2;
            rec[start..start + 2].copy_from_slice(&unit.to_le_bytes());
        }
        rec
    }

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn append_all(records: &[Vec<u8>], cursor: i64) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&cursor.to_le_bytes());
        for rec in records {
            buf.extend_from_slice(rec);
        }
        buf
    }

    type EntryTuple = (u64, u64, String, bool, bool, bool);

    fn snapshot_tuples(snapshot: &UsnSnapshot) -> Vec<EntryTuple> {
        snapshot
            .records()
            .iter()
            .map(|rec| {
                (
                    rec.frn,
                    rec.parent_frn,
                    snapshot.record_name(rec).to_owned(),
                    rec.is_dir(),
                    rec.is_hidden(),
                    rec.is_system(),
                )
            })
            .collect()
    }

    fn parser_tuples(buf: &[u8]) -> (Option<i64>, Vec<EntryTuple>) {
        let (next, entries) = parse_usn_record_v2_buffer(buf);
        (
            next,
            entries
                .into_iter()
                .map(|(_, e)| {
                    (
                        e.frn,
                        e.parent_frn,
                        e.name,
                        e.is_dir,
                        e.is_hidden,
                        e.is_system,
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn flat_snapshot_append_matches_v2_parser_across_unicode_and_special_records() {
        let emoji_units = utf16("crab_🦀_文档.txt");
        // Unpaired high surrogate, unpaired low surrogate, and valid surrogate pair around them.
        let lone_surrogates = vec![0xD800, 0x0061, 0xDC00, 0xD83E, 0xDD80];
        let empty_name = {
            let mut rec = encode_usn_record(2, 99, 5, &[], FILE_ATTRIBUTE_DIRECTORY);
            // Even with an out-of-range name_offset, name_len == 0 must be skipped cleanly.
            rec[58..60].copy_from_slice(&999u16.to_le_bytes());
            rec
        };
        let reparse = encode_usn_record(
            2,
            40,
            5,
            &utf16("junction_link"),
            FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY,
        );
        let v3 = encode_usn_record(3, 41, 5, &utf16("v3_record.txt"), 0);
        let records = vec![
            encode_usn_record(2, 10, 5, &utf16("Alpha.TXT"), FILE_ATTRIBUTE_HIDDEN),
            encode_usn_record(
                2,
                11,
                5,
                &utf16("中文目录"),
                FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_SYSTEM,
            ),
            encode_usn_record(2, 12, 11, &emoji_units, 0),
            encode_usn_record(2, 13, 11, &lone_surrogates, 0),
            empty_name,
            reparse,
            v3,
        ];
        let buf = append_all(&records, 987_654);

        let mut snapshot = UsnSnapshot::new(
            r"E:\".into(),
            UsnJournalCursor {
                journal_id: 1,
                next_usn: 0,
            },
        );
        let mut scratch = Vec::with_capacity(256);
        // Reuse a non-empty scratch buffer to verify it is cleared between records.
        scratch.extend_from_slice(&[0xFFFF, 0xFFFF]);
        let next = append_usn_buffer_to_snapshot(&buf, &mut snapshot, &mut scratch);

        let (expected_next, expected_tuples) = parser_tuples(&buf);
        assert_eq!(next, expected_next);
        assert_eq!(next, Some(987_654));
        assert_eq!(snapshot_tuples(&snapshot), expected_tuples);
        assert_eq!(snapshot.len(), 4);
        assert!(!snapshot.is_empty());
    }

    #[test]
    fn flat_snapshot_append_matches_parser_on_truncated_and_short_buffers() {
        assert_eq!(
            append_usn_buffer_to_snapshot(
                &[1, 2, 3],
                &mut UsnSnapshot::new(
                    String::new(),
                    UsnJournalCursor {
                        journal_id: 0,
                        next_usn: 0
                    }
                ),
                &mut Vec::new()
            ),
            None
        );
        assert_eq!(parse_usn_record_v2_buffer(&[1, 2, 3]).0, None);

        let good_a = encode_usn_record(2, 10, 5, &utf16("a.txt"), 0);
        let good_b = encode_usn_record(2, 11, 5, &utf16("b.txt"), 0);
        // Bad trailing record: header claims record_len smaller than fixed header.
        let mut bad = vec![0u8; 60];
        bad[0..4].copy_from_slice(&40u32.to_le_bytes());
        bad[4..6].copy_from_slice(&2u16.to_le_bytes());
        let buf = append_all(&[good_a, good_b.clone(), bad], 555);

        let mut snapshot = UsnSnapshot::new(
            r"D:\".into(),
            UsnJournalCursor {
                journal_id: 0,
                next_usn: 0,
            },
        );
        let mut scratch = Vec::new();
        let next = append_usn_buffer_to_snapshot(&buf, &mut snapshot, &mut scratch);
        let (expected_next, expected_tuples) = parser_tuples(&buf);
        assert_eq!(next, None);
        assert_eq!(expected_next, None);
        assert_eq!(snapshot_tuples(&snapshot), expected_tuples);
        assert_eq!(snapshot.len(), 2);

        // Odd byte name_len must also fail identically.
        let mut odd_name = good_b;
        odd_name[56..58].copy_from_slice(&3u16.to_le_bytes());
        odd_name.truncate(63);
        let buf2 = append_all(&[odd_name], 777);
        let mut snapshot2 = UsnSnapshot::new(
            r"D:\".into(),
            UsnJournalCursor {
                journal_id: 0,
                next_usn: 0,
            },
        );
        let next2 = append_usn_buffer_to_snapshot(&buf2, &mut snapshot2, &mut Vec::new());
        let (exp_next2, exp_tuples2) = parser_tuples(&buf2);
        assert_eq!(next2, exp_next2);
        assert_eq!(next2, None);
        assert_eq!(snapshot_tuples(&snapshot2), exp_tuples2);
    }

    #[test]
    fn flat_snapshot_utf8_truncation_respects_char_boundary() {
        // 25,000 CJK chars = 75,000 UTF-8 bytes > u16::MAX, encoded as UTF-16 (25,000 code units).
        let long_units = vec!['中' as u16; 25_000];
        let mut snapshot = UsnSnapshot::new(
            String::new(),
            UsnJournalCursor {
                journal_id: 0,
                next_usn: 0,
            },
        );
        snapshot.push_utf16(10, 5, &long_units, FILE_ATTRIBUTE_DIRECTORY);
        assert_eq!(snapshot.len(), 1);
        let rec = snapshot.records()[0];
        let name = snapshot.record_name(&rec);
        assert!(name.len() <= u16::MAX as usize);
        assert_eq!(name, "中".repeat(name.chars().count()));
        assert!(rec.name_off == 0);

        // Compare with push_span truncation on the same owned string.
        let mut via_entries = UsnSnapshot::from_entries(
            String::new(),
            UsnJournalCursor {
                journal_id: 0,
                next_usn: 0,
            },
            vec![UsnVolumeEntry {
                frn: 10,
                parent_frn: 5,
                name: name.to_owned(),
                is_dir: true,
                is_hidden: false,
                is_system: false,
            }],
        );
        assert_eq!(via_entries.record_name(&via_entries.records()[0]), name);
        snapshot.shrink_to_fit();
        assert_eq!(snapshot.len(), 1);
        via_entries.shrink_to_fit();
    }
}
