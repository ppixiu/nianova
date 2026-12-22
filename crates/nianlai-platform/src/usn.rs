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

/// Full MFT enumeration snapshot for an NTFS volume paired with its journal cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnSnapshot {
    pub volume_root: String,
    pub cursor: UsnJournalCursor,
    pub entries: Vec<UsnVolumeEntry>,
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
    UnsupportedPlatform,
    Io(String),
}

impl fmt::Display for UsnUnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied => write!(f, "access denied opening NTFS volume"),
            Self::NotNtfs => write!(f, "volume filesystem is not NTFS"),
            Self::JournalInactive => write!(f, "NTFS USN journal is inactive or was reset"),
            Self::UnsupportedPlatform => {
                write!(f, "NTFS USN journal is not supported on this platform")
            }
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

/// Enumerates all non-reparse MFT entries on an NTFS volume and captures the journal cursor.
///
/// When `cancel` is provided and becomes `true`, enumeration aborts between ioctl batches with
/// `Err(UsnUnavailableReason::Io("cancelled".into()))`.
pub fn snapshot_ntfs_volume(
    volume_root: &str,
    cancel: Option<&AtomicBool>,
) -> std::result::Result<UsnSnapshot, UsnUnavailableReason> {
    #[cfg(target_os = "windows")]
    {
        crate::windows::usn::snapshot_ntfs_volume(volume_root, cancel)
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::snapshot_ntfs_volume(volume_root, cancel)
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::snapshot_ntfs_volume(volume_root, cancel)
    }
}

/// Performs a non-blocking poll of USN journal changes after `cursor`.
pub fn read_ntfs_usn_changes(
    volume_root: &str,
    cursor: &UsnJournalCursor,
    reason_mask: u32,
) -> std::result::Result<(UsnJournalCursor, Vec<UsnRecordEvent>), UsnUnavailableReason> {
    #[cfg(target_os = "windows")]
    {
        crate::windows::usn::read_ntfs_usn_changes(volume_root, cursor, reason_mask)
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::read_ntfs_usn_changes(volume_root, cursor, reason_mask)
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::read_ntfs_usn_changes(volume_root, cursor, reason_mask)
    }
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
            "拈来文档.txt",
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
                    name: "拈来文档.txt".into(),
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
