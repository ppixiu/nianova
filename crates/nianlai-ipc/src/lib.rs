//! Pure-Rust IPC framing and strictly read-only protocol definitions for `nianlai-indexd`.

pub mod framing;
pub mod protocol;

pub use framing::{
    FRAME_HEADER_BYTES, IpcFrameError, MAX_FRAME_BYTES, PROTOCOL_MAGIC, PROTOCOL_VERSION,
    read_frame, write_frame,
};
pub use protocol::{
    BoundRootDto, CategoryCountsDto, DEFAULT_PIPE_NAME, ExclusionConfigDto, ExclusionRuleDto,
    ExclusionRuleKindDto, IndexModeDto, IndexRequest, IndexResponse, IndexStatusDto, RuleDiffDto,
    SearchHitDto, VolumeBackendStatusDto, VolumeIdentityDto,
};

#[cfg(test)]
mod tests {
    use std::io::{Cursor, ErrorKind};

    use nianlai_ext_sdk::{FileCategory, FileEntry, SearchResultItem};

    #[test]
    fn volume_v1_frame_rejects_incompatible_peer() {
        let mut frame = encode_header(PROTOCOL_MAGIC, 1, 1).to_vec();
        frame.push(0);
        assert!(matches!(
            read_frame::<_, IndexRequest>(&mut Cursor::new(frame)),
            Err(IpcFrameError::UnsupportedVersion { actual: 1, .. })
        ));
    }

    #[test]
    fn ranked_ipc_rejects_old_frames_and_round_trips_page() {
        let request = IndexRequest::RankedPage {
            request_id: 4,
            session_id: 3,
            query: "report".to_owned(),
            category: FileCategory::All,
            page_size: 100,
            cursor: None,
            context: protocol::SearchContextDto {
                now_ms: 0,
                usage: vec![],
                app_paths: vec![],
            },
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &request).unwrap();
        assert_eq!(
            read_frame::<_, IndexRequest>(&mut Cursor::new(&buf)).unwrap(),
            request
        );
        buf[4..6].copy_from_slice(&3u16.to_le_bytes());
        assert!(matches!(
            read_frame::<_, IndexRequest>(&mut Cursor::new(&buf)),
            Err(IpcFrameError::UnsupportedVersion { actual: 3, .. })
        ));
        assert!(DEFAULT_PIPE_NAME.ends_with(".v4"));
    }

    use super::*;

    fn sample_exclusion_config() -> ExclusionConfigDto {
        ExclusionConfigDto {
            rules: vec![
                ExclusionRuleDto {
                    id: "rule-dir".into(),
                    kind: ExclusionRuleKindDto::Directory,
                    pattern: r"C:\Windows\Temp".into(),
                    enabled: true,
                    source_pack: Some("system-cache".into()),
                },
                ExclusionRuleDto {
                    id: "rule-glob".into(),
                    kind: ExclusionRuleKindDto::GlobPattern,
                    pattern: "node_modules".into(),
                    enabled: true,
                    source_pack: Some("dev".into()),
                },
                ExclusionRuleDto {
                    id: "rule-ext".into(),
                    kind: ExclusionRuleKindDto::Extension,
                    pattern: ".tmp".into(),
                    enabled: false,
                    source_pack: None,
                },
            ],
            exclude_hidden: true,
            exclude_system: true,
            max_file_size_bytes: Some(500 * 1024 * 1024),
        }
    }

    fn sample_search_hit() -> SearchHitDto {
        SearchHitDto {
            item: SearchResultItem {
                id: "file:42".into(),
                title: "季度报告.docx".into(),
                subtitle: r"D:\Docs".into(),
                kind_label: "文档".into(),
                icon_key: Some("document".into()),
                file_entry: Some(FileEntry {
                    id: 42,
                    name: "季度报告.docx".into(),
                    path: r"D:\Docs\季度报告.docx".into(),
                    parent_dir: r"D:\Docs".into(),
                    extension: "docx".into(),
                    category: FileCategory::Document,
                    size_bytes: 2048,
                    modified_ts: 1_766_000_000,
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                }),
                command_id: None,
                payload: None,
                score: 980,
                is_top_row: false,
                source_name: "index".into(),
            },
            score: 980,
        }
    }

    fn encode_header(magic: [u8; 4], version: u16, len: u32) -> [u8; FRAME_HEADER_BYTES] {
        let mut header = [0u8; FRAME_HEADER_BYTES];
        header[0..4].copy_from_slice(&magic);
        header[4..6].copy_from_slice(&version.to_le_bytes());
        header[6..10].copy_from_slice(&len.to_le_bytes());
        header
    }

    #[test]
    fn round_trip_all_index_request_variants() {
        let requests = vec![
            IndexRequest::Ping,
            IndexRequest::GetStatus,
            IndexRequest::SetRoots {
                roots: vec![r"C:\".into(), r"D:\Projects".into()],
            },
            IndexRequest::SetExclusions {
                config: sample_exclusion_config(),
            },
            IndexRequest::SetPaused { paused: true },
            IndexRequest::TriggerRescan,
            IndexRequest::Query {
                request_id: 12345,
                query: "jdbg".into(),
                category: FileCategory::Document,
                limit: 50,
                mru_boost: vec![(r"D:\Docs\季度报告.docx".into(), 120)],
            },
        ];

        for request in requests {
            let mut buf = Vec::new();
            write_frame(&mut buf, &request).expect("write_frame should succeed");

            assert_eq!(&buf[0..4], &PROTOCOL_MAGIC);
            assert_eq!(&buf[4..6], &PROTOCOL_VERSION.to_le_bytes());
            let payload_len = u32::from_le_bytes([buf[6], buf[7], buf[8], buf[9]]) as usize;
            assert_eq!(payload_len, buf.len() - FRAME_HEADER_BYTES);

            let mut cursor = Cursor::new(buf);
            let decoded: IndexRequest = read_frame(&mut cursor).expect("read_frame should succeed");
            assert_eq!(decoded, request);
        }
    }

    #[test]
    fn round_trip_all_index_response_variants() {
        let responses = vec![
            IndexResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                service_version: "0.1.0".into(),
            },
            IndexResponse::Ack,
            IndexResponse::Status(IndexStatusDto {
                mode: IndexModeDto::ServiceConnected,
                file_count: 150_000,
                dir_count: 12_345,
                last_updated_ts: 1_766_100_000,
                is_paused: false,
                is_scanning: true,
                volumes: vec![
                    VolumeBackendStatusDto::UsnMft {
                        volume: r"C:\".into(),
                    },
                    VolumeBackendStatusDto::DirFallback {
                        volume: r"E:\".into(),
                        reason: "exFAT volume".into(),
                    },
                ],
                service_version: "0.1.0".into(),
                offline_roots: 0,
                volume_epoch: 0,
            }),
            IndexResponse::ExclusionsApplied(RuleDiffDto {
                has_additions: true,
                has_removals: true,
                needs_full_rescan: false,
                removed_dirs: vec![r"D:\Cache".into()],
                newly_excluded_count: 42,
            }),
            IndexResponse::QueryResult {
                request_id: 99,
                hits: vec![
                    sample_search_hit(),
                    SearchHitDto {
                        item: SearchResultItem {
                            id: "cmd:1".into(),
                            title: "Open".into(),
                            subtitle: "".into(),
                            kind_label: "命令".into(),
                            icon_key: None,
                            file_entry: None,
                            command_id: Some("core.open".into()),
                            payload: Some("arg".into()),
                            score: 100,
                            is_top_row: true,
                            source_name: "core".into(),
                        },
                        score: 100,
                    },
                ],
                counts: CategoryCountsDto {
                    all: 20,
                    app: 2,
                    document: 5,
                    image: 3,
                    video: 1,
                    audio: 1,
                    code: 4,
                    archive: 1,
                    folder: 2,
                    other: 1,
                },
            },
            IndexResponse::Error {
                code: "E_INVALID".into(),
                message: "invalid query".into(),
            },
        ];

        for response in responses {
            let mut buf = Vec::new();
            write_frame(&mut buf, &response).expect("write_frame should succeed");

            let mut cursor = Cursor::new(buf);
            let decoded: IndexResponse =
                read_frame(&mut cursor).expect("read_frame should succeed");
            assert_eq!(decoded, response);
        }
    }

    #[test]
    fn read_frame_rejects_invalid_magic() {
        let header = encode_header(*b"BAD!", PROTOCOL_VERSION, 0);
        let mut cursor = Cursor::new(header);
        let err = read_frame::<_, IndexRequest>(&mut cursor).expect_err("must reject bad magic");
        assert!(matches!(err, IpcFrameError::InvalidMagic(m) if m == *b"BAD!"));
    }

    #[test]
    fn read_frame_rejects_unsupported_version() {
        let wrong_version = PROTOCOL_VERSION + 1;
        let header = encode_header(PROTOCOL_MAGIC, wrong_version, 0);
        let mut cursor = Cursor::new(header);
        let err =
            read_frame::<_, IndexRequest>(&mut cursor).expect_err("must reject wrong version");
        assert!(matches!(
            err,
            IpcFrameError::UnsupportedVersion {
                expected: PROTOCOL_VERSION,
                actual,
            } if actual == wrong_version
        ));
    }

    #[test]
    fn read_frame_rejects_oversized_length_before_allocating() {
        for bad_len in [(MAX_FRAME_BYTES as u32) + 1, u32::MAX] {
            let header = encode_header(PROTOCOL_MAGIC, PROTOCOL_VERSION, bad_len);
            let mut cursor = Cursor::new(header);
            let err =
                read_frame::<_, IndexRequest>(&mut cursor).expect_err("must reject oversized len");
            assert!(matches!(
                err,
                IpcFrameError::FrameTooLarge {
                    len,
                    max: MAX_FRAME_BYTES,
                } if len == bad_len as usize
            ));
        }
    }

    #[test]
    fn read_frame_rejects_truncated_header_and_payload() {
        for bytes in [&[][..], &PROTOCOL_MAGIC[..], &PROTOCOL_MAGIC[..3]] {
            let mut cursor = Cursor::new(bytes);
            let err = read_frame::<_, IndexRequest>(&mut cursor)
                .expect_err("must reject truncated header");
            assert!(matches!(err, IpcFrameError::Io(io) if io.kind() == ErrorKind::UnexpectedEof));
        }

        let nine_bytes = &encode_header(PROTOCOL_MAGIC, PROTOCOL_VERSION, 0)[..9];
        let mut cursor = Cursor::new(nine_bytes);
        let err =
            read_frame::<_, IndexRequest>(&mut cursor).expect_err("must reject 9-byte header");
        assert!(matches!(err, IpcFrameError::Io(io) if io.kind() == ErrorKind::UnexpectedEof));

        let mut truncated = encode_header(PROTOCOL_MAGIC, PROTOCOL_VERSION, 4).to_vec();
        truncated.extend_from_slice(&[1, 2]);
        let mut cursor = Cursor::new(truncated);
        let err =
            read_frame::<_, IndexRequest>(&mut cursor).expect_err("must reject truncated payload");
        assert!(matches!(err, IpcFrameError::Io(io) if io.kind() == ErrorKind::UnexpectedEof));
    }

    #[test]
    fn write_frame_rejects_payload_exceeding_max_frame_bytes() {
        let oversized = IndexRequest::SetRoots {
            roots: vec!["a".repeat(MAX_FRAME_BYTES + 1)],
        };
        let mut buf = Vec::new();
        let err = write_frame(&mut buf, &oversized).expect_err("must reject oversized payload");
        assert!(matches!(
            err,
            IpcFrameError::FrameTooLarge {
                len,
                max: MAX_FRAME_BYTES,
            } if len > MAX_FRAME_BYTES
        ));
        assert!(buf.is_empty(), "writer must remain untouched on error");
    }

    #[test]
    fn read_frame_rejects_corrupt_payload() {
        let mut frame = encode_header(PROTOCOL_MAGIC, PROTOCOL_VERSION, 1).to_vec();
        frame.push(0xFF); // invalid enum discriminant
        let mut cursor = Cursor::new(frame);
        let err = read_frame::<_, IndexRequest>(&mut cursor)
            .expect_err("must reject corrupt postcard payload");
        assert!(matches!(err, IpcFrameError::Codec(_)));
    }
}
