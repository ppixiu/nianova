//! Pure value-type contracts and extension traits for Nianova.

pub mod capture;
pub mod contributions;
pub mod error;
pub mod extension;
pub mod file;
pub mod hotkey;
pub mod manifest;
pub mod ocr;
pub mod storage;
pub mod validation;

pub use capture::{
    CapturedRegionFrame, DetectedWindow, HostFileExporter, HostRegionCaptureSession,
    HostScreenCapture, MAX_CAPTURE_PIXELS, ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect,
    ScreenSnapshot, ScrollTargetStatus, WindowRegion, WindowRegionKind, WindowRegionStage,
};
pub use contributions::{
    ActionGroup, ChunkedTextSource, ClipboardPayload, ClipboardReadResult, ClipboardSubscription,
    CommandContribution, CommandHandler, ContextActionContribution, ContextActionSort,
    ContextMenuPolicy, FileChunkRead, FilePrefixRead, HostCapability, HostClipboard,
    HostClipboardMonitor, HostFileReader, HostNotifier, HostShellLauncher, HostThumbnailProvider,
    HotkeyContribution, HotkeySlotInfo, InstalledBrowserInfo, PluginContributionSummary,
    PreviewContent, PreviewProvider, PreviewProviderInfo, ResolvedContextAction, SearchProvider,
    SearchQuery, SearchResultAction, SearchResultItem, SearchResultPlacement, SettingField,
    SettingFieldKind, TextChunk, TrayEntryContribution,
};
pub use error::{NianovaError, Result};
pub use extension::{ExtensionHost, NianovaExtension};
pub use file::{FileCategory, FileEntry, FilePredicate};
pub use hotkey::HotkeySpec;
pub use manifest::{EXT_API_VERSION, ExtensionKind, ExtensionManifest, Permission};
pub use ocr::{
    HostOcr, OCR_ENGINE_PPOCR_V6_SMALL, OCR_ENGINE_PPOCR_V6_TINY, OCR_ENGINE_SYSTEM,
    OCR_LANGUAGE_AUTO, OcrEngineInfo, OcrEngineStatus, OcrImage, OcrLanguageInfo, OcrLine, OcrRect,
    OcrRequest, OcrResult, OcrStatusSubscription, OcrWord,
};
pub use storage::{BlobRef, ExtBlobBucket, ExtensionStorage, StorageBucket};
pub use validation::{is_windows_reserved_name, validate_namespaced_id, validate_safe_segment};

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn sample_manifest(kind: ExtensionKind) -> ExtensionManifest {
        ExtensionManifest {
            id: "official.clipboard".into(),
            display_name: "剪切板".into(),
            version: "1.0.0".into(),
            api_version: EXT_API_VERSION,
            kind,
            description: "Clipboard history".into(),
            icon_key: Some("clipboard".into()),
            permissions: vec![Permission::ClipboardRead, Permission::Storage],
            can_disable: kind != ExtensionKind::Core,
            default_enabled: true,
        }
    }

    fn sample_entry(name: &str, ext: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            id: 1,
            name: name.into(),
            path: format!("C:\\test\\{name}"),
            parent_dir: "C:\\test".into(),
            extension: ext.into(),
            category: FileCategory::from_extension(ext, is_dir),
            size_bytes: 128,
            modified_ts: 1_700_000_000,
            is_dir,
            is_hidden: false,
            is_system: false,
        }
    }

    #[test]
    fn validate_safe_segment_accepts_valid_names() {
        for valid in ["data", "my-ns_1", "image.png", "foo.con", ".hidden", "设置"] {
            assert!(
                validate_safe_segment(valid).is_ok(),
                "expected valid segment: {valid:?}"
            );
        }
    }

    #[test]
    fn validate_safe_segment_rejects_traversal_separators_and_reserved_names() {
        for invalid in [
            "",
            " ",
            "has space",
            "tab\there",
            "..",
            ".",
            "a..b",
            "a/b",
            "a\\b",
            "C:foo",
            "a\0b",
            "a\nb",
            "trailing.",
            "trailing ",
            "a<b",
            "a*b",
            "CON",
            "con",
            "Prn",
            "AUX",
            "nul",
            "CON.txt",
            "com1",
            "COM9.bin",
            "lpt1",
            "LPT9.tar.gz",
            "CONIN$",
            "conout$.txt",
            "COM¹",
            "com².log",
            "COM³",
            "LPT¹",
            "lpt²",
            "LPT³",
        ] {
            assert!(
                matches!(
                    validate_safe_segment(invalid),
                    Err(NianovaError::InvalidKey(_))
                ),
                "expected InvalidKey for {invalid:?}"
            );
        }

        let max_seg = "a".repeat(128);
        assert!(validate_safe_segment(&max_seg).is_ok());
        let too_long_seg = "a".repeat(129);
        assert!(matches!(
            validate_safe_segment(&too_long_seg),
            Err(NianovaError::InvalidKey(_))
        ));
    }

    #[test]
    fn windows_reserved_name_detection() {
        for reserved in [
            "CON",
            "con",
            "CON .txt",
            "PRN   ",
            "AUX.log",
            "nul",
            "CONIN$",
            "conin$.txt",
            "CONOUT$",
            "conout$ .bin",
            "COM1",
            "com9.txt",
            "LPT1",
            "lpt9",
            "COM¹",
            "com²",
            "COM³.txt",
            "LPT¹",
            "lpt²",
            "LPT³ .log",
        ] {
            assert!(
                is_windows_reserved_name(reserved),
                "expected reserved name: {reserved:?}"
            );
        }
        for allowed in [
            "", "   ", ".txt", "COM0", "COM10", "LPT0", "COM¹²", "console", "foo.con",
        ] {
            assert!(
                !is_windows_reserved_name(allowed),
                "expected non-reserved name: {allowed:?}"
            );
        }
    }

    #[test]
    fn validate_namespaced_id_rules() {
        for valid in [
            "calc",
            "official.clipboard",
            "official.capture.pin_image",
            "third-party_1.tool-2",
        ] {
            assert!(
                validate_namespaced_id(valid).is_ok(),
                "expected valid id: {valid:?}"
            );
        }
        for invalid in [
            "",
            ".official",
            "official.",
            "official..calc",
            "official/calc",
            "official\\calc",
            "official:calc",
            "official calc",
            "official.CON",
            "official.con",
            "official.App",
            "Official.calc",
            "A",
            "CON.txt",
            "com1.ext",
            "中文.id",
        ] {
            assert!(
                matches!(
                    validate_namespaced_id(invalid),
                    Err(NianovaError::InvalidKey(_))
                ),
                "expected InvalidKey for {invalid:?}"
            );
        }

        let max_id = format!("{}.{}", "a".repeat(127), "b".repeat(127));
        assert_eq!(max_id.len(), 255);
        assert!(validate_namespaced_id(&max_id).is_ok());

        let too_long_id = format!("{}.{}", "a".repeat(127), "b".repeat(128));
        assert_eq!(too_long_id.len(), 256);
        assert!(matches!(
            validate_namespaced_id(&too_long_id),
            Err(NianovaError::InvalidKey(_))
        ));

        let too_long_segment = "a".repeat(129);
        assert!(matches!(
            validate_namespaced_id(&too_long_segment),
            Err(NianovaError::InvalidKey(_))
        ));
    }

    #[test]
    fn manifest_validate_invariants() {
        assert!(
            sample_manifest(ExtensionKind::OfficialExtension)
                .validate()
                .is_ok()
        );
        assert!(sample_manifest(ExtensionKind::Core).validate().is_ok());

        let mut bad_api = sample_manifest(ExtensionKind::OfficialFeature);
        bad_api.api_version = EXT_API_VERSION + 1;
        assert!(matches!(
            bad_api.validate(),
            Err(NianovaError::IncompatibleApiVersion {
                expected: EXT_API_VERSION,
                actual,
            }) if actual == EXT_API_VERSION + 1
        ));

        let mut core_disableable = sample_manifest(ExtensionKind::Core);
        core_disableable.can_disable = true;
        assert!(matches!(
            core_disableable.validate(),
            Err(NianovaError::InvalidInput(_))
        ));

        let mut core_disabled_default = sample_manifest(ExtensionKind::Core);
        core_disabled_default.default_enabled = false;
        assert!(matches!(
            core_disabled_default.validate(),
            Err(NianovaError::InvalidInput(_))
        ));

        let mut bad_id = sample_manifest(ExtensionKind::ThirdParty);
        bad_id.id = "bad/id".into();
        assert!(matches!(
            bad_id.validate(),
            Err(NianovaError::InvalidKey(_))
        ));

        let mut empty_name = sample_manifest(ExtensionKind::ThirdParty);
        empty_name.display_name = "   ".into();
        assert!(matches!(
            empty_name.validate(),
            Err(NianovaError::InvalidInput(_))
        ));

        let mut empty_ver = sample_manifest(ExtensionKind::ThirdParty);
        empty_ver.version = "".into();
        assert!(matches!(
            empty_ver.validate(),
            Err(NianovaError::InvalidInput(_))
        ));
    }

    #[test]
    fn file_category_classification_and_filters() {
        assert_eq!(
            FileCategory::from_extension("png", true),
            FileCategory::Folder
        );
        assert_eq!(
            FileCategory::from_extension(".EXE", false),
            FileCategory::App
        );
        assert_eq!(
            FileCategory::from_extension("pdf", false),
            FileCategory::Document
        );
        assert_eq!(
            FileCategory::from_extension(".JPG", false),
            FileCategory::Image
        );
        assert_eq!(
            FileCategory::from_extension("mp4", false),
            FileCategory::Video
        );
        assert_eq!(
            FileCategory::from_extension("flac", false),
            FileCategory::Audio
        );
        assert_eq!(
            FileCategory::from_extension("rs", false),
            FileCategory::Code
        );
        assert_eq!(
            FileCategory::from_extension("ts", false),
            FileCategory::Code
        );
        assert_eq!(
            FileCategory::from_extension("zip", false),
            FileCategory::Archive
        );
        assert_eq!(
            FileCategory::from_extension("unknownxyz", false),
            FileCategory::Other
        );
        assert_eq!(FileCategory::all_filters().len(), 10);
        assert_eq!(FileCategory::all_filters()[0], FileCategory::All);
    }

    #[test]
    fn file_predicate_matching() {
        let img = sample_entry("photo.PNG", ".PNG", false);
        let dir = sample_entry("png", "png", true);
        let no_ext = sample_entry("Makefile", "", false);

        assert!(FilePredicate::Any.matches(&img));
        assert!(FilePredicate::Any.matches(&dir));
        assert!(FilePredicate::FileOnly.matches(&img));
        assert!(!FilePredicate::FileOnly.matches(&dir));
        assert!(FilePredicate::DirOnly.matches(&dir));
        assert!(!FilePredicate::DirOnly.matches(&img));

        let img_exts = FilePredicate::Extensions(vec!["jpg".into(), ".png".into()]);
        assert!(img_exts.matches(&img));
        assert!(!img_exts.matches(&dir));
        assert!(!img_exts.matches(&no_ext));

        let img_cats = FilePredicate::Categories(vec![FileCategory::Image]);
        assert!(img_cats.matches(&img));
        assert!(!img_cats.matches(&dir));
        assert!(FilePredicate::Categories(vec![FileCategory::All]).matches(&dir));
    }

    #[test]
    fn hotkey_parse_display_canonical_and_eq_hash() {
        let a = HotkeySpec::parse("Alt+space").unwrap();
        let b = HotkeySpec::parse("alt + SPACE").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.display(), "Alt+Space");
        assert_eq!(a.canonical_key(), "alt+space");
        assert_eq!(b.canonical_key(), "alt+space");

        let mut set = HashSet::new();
        set.insert(a);
        assert!(set.contains(&b));

        let c = HotkeySpec::parse("shift+control+p").unwrap();
        assert_eq!(c.display(), "Ctrl+Shift+P");
        assert_eq!(c.canonical_key(), "ctrl+shift+p");

        let d = HotkeySpec::parse("Win+Esc").unwrap();
        assert_eq!(d.display(), "Meta+Escape");
        assert_eq!(d.canonical_key(), "meta+escape");

        for invalid in [
            "",
            "   ",
            "Alt+",
            "+Space",
            "Ctrl+Alt",
            "Ctrl+A+B",
            "Alt+Alt+A",
        ] {
            assert!(
                HotkeySpec::parse(invalid).is_err(),
                "expected parse error for {invalid:?}"
            );
        }
    }

    #[test]
    fn serde_round_trips() {
        let blob = BlobRef {
            bucket: StorageBucket::Data,
            namespace: "official.clipboard".into(),
            key: "item-42.png".into(),
        };
        let blob_json = serde_json::to_string(&blob).unwrap();
        let blob_back: BlobRef = serde_json::from_str(&blob_json).unwrap();
        assert_eq!(blob, blob_back);

        let manifest = sample_manifest(ExtensionKind::OfficialExtension);
        let manifest_json = serde_json::to_string(&manifest).unwrap();
        let manifest_back: ExtensionManifest = serde_json::from_str(&manifest_json).unwrap();
        assert_eq!(manifest, manifest_back);

        let fields = vec![
            SettingField {
                key: "enabled".into(),
                label: "启用".into(),
                description: "是否启用".into(),
                kind: SettingFieldKind::Toggle { default: true },
            },
            SettingField {
                key: "limit".into(),
                label: "上限".into(),
                description: "最大条数".into(),
                kind: SettingFieldKind::Number {
                    default: 100,
                    min: 10,
                    max: 1000,
                },
            },
            SettingField {
                key: "prefix".into(),
                label: "前缀".into(),
                description: "触发前缀".into(),
                kind: SettingFieldKind::Text {
                    default: "=".into(),
                    placeholder: "输入前缀".into(),
                },
            },
            SettingField {
                key: "theme".into(),
                label: "主题".into(),
                description: "界面主题".into(),
                kind: SettingFieldKind::Select {
                    default: "teal".into(),
                    options: vec![("teal".into(), "青绿".into())],
                },
            },
            SettingField {
                key: "shortcut".into(),
                label: "快捷键".into(),
                description: "唤起快捷键".into(),
                kind: SettingFieldKind::Hotkey {
                    default: Some(HotkeySpec::parse("Alt+V").unwrap()),
                },
            },
        ];
        let fields_json = serde_json::to_string(&fields).unwrap();
        let fields_back: Vec<SettingField> = serde_json::from_str(&fields_json).unwrap();
        assert_eq!(fields, fields_back);
    }

    #[test]
    fn extension_kind_labels_and_new_contract_round_trips() {
        assert_eq!(ExtensionKind::Core.label(), "核心");
        assert_eq!(ExtensionKind::OfficialFeature.label(), "官方功能");
        assert_eq!(ExtensionKind::OfficialExtension.label(), "官方插件");
        assert_eq!(ExtensionKind::ThirdParty.label(), "第三方插件");

        let policy: ContextMenuPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, ContextMenuPolicy::default());
        assert_eq!(policy.sort_mode, ContextActionSort::Order);
        assert!(policy.pinned_action_ids.is_empty());

        let chunk = TextChunk {
            text: "hello".into(),
            start_offset: 0,
            next_offset: 5,
            total_size: 10,
            eof: false,
        };
        let chunk_back: TextChunk =
            serde_json::from_str(&serde_json::to_string(&chunk).unwrap()).unwrap();
        assert_eq!(chunk, chunk_back);

        let thumb = PreviewContent::ImageThumbnail {
            png_bytes: vec![1, 2, 3],
            width: Some(64),
            height: Some(32),
            path: "C:\\a.mp4".into(),
        };
        let thumb_back: PreviewContent =
            serde_json::from_str(&serde_json::to_string(&thumb).unwrap()).unwrap();
        assert_eq!(thumb, thumb_back);
    }

    #[test]
    fn clipboard_types_serde_subscription_drop_and_defaults() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let payloads = vec![
            ClipboardPayload::Text("hello 你好".into()),
            ClipboardPayload::ImagePng {
                png_bytes: vec![137, 80, 78, 71],
                width: 2,
                height: 3,
            },
            ClipboardPayload::Files(vec![r"C:\docs\报告.pdf".into(), r"C:\a\b.txt".into()]),
        ];
        for payload in payloads {
            let json = serde_json::to_string(&payload).unwrap();
            let back: ClipboardPayload = serde_json::from_str(&json).unwrap();
            assert_eq!(payload, back);
        }

        let outcomes = vec![
            ClipboardReadResult::Empty,
            ClipboardReadResult::SensitiveSkipped,
            ClipboardReadResult::Unsupported,
            ClipboardReadResult::Content {
                payload: ClipboardPayload::Text("copied".into()),
                sequence: 42,
            },
        ];
        for outcome in outcomes {
            let json = serde_json::to_string(&outcome).unwrap();
            let back: ClipboardReadResult = serde_json::from_str(&json).unwrap();
            assert_eq!(outcome, back);
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let sub = ClipboardSubscription::new(move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(sub);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(ClipboardSubscription::noop());

        struct MinimalClipboard(Arc<AtomicUsize>);
        impl HostClipboard for MinimalClipboard {
            fn write_text(&self, _text: &str) -> Result<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let writes = Arc::new(AtomicUsize::new(0));
        let clip = MinimalClipboard(Arc::clone(&writes));
        assert_eq!(
            clip.write_payload(&ClipboardPayload::Text("ok".into()))
                .unwrap(),
            0
        );
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert!(matches!(
            clip.write_payload(&ClipboardPayload::ImagePng {
                png_bytes: vec![],
                width: 0,
                height: 0,
            }),
            Err(NianovaError::Platform(_))
        ));
        assert!(matches!(
            clip.write_payload(&ClipboardPayload::Files(vec![])),
            Err(NianovaError::Platform(_))
        ));
        assert_eq!(
            clip.read_current().unwrap(),
            ClipboardReadResult::Unsupported
        );
        assert_eq!(clip.sequence_number(), 0);
        assert_eq!(clip.capture_foreground_window(), None);
        assert!(!clip.paste_to_target(Some(1)).unwrap());
    }

    fn base_item() -> SearchResultItem {
        SearchResultItem {
            id: "plugin:42".into(),
            title: "示例结果".into(),
            subtitle: "来自插件".into(),
            kind_label: "工具".into(),
            icon_key: Some("star".into()),
            file_entry: None,
            command_id: Some("plugin.run".into()),
            payload: Some("{\"x\":1}".into()),
            score: 123,
            is_top_row: true,
            source_name: "测试插件".into(),
            placement: Some(SearchResultPlacement::Top),
            secondary_actions: vec![
                SearchResultAction {
                    id: "act.primary".into(),
                    label: "主操作".into(),
                    command_id: "plugin.primary".into(),
                    payload: Some("--flag=1".into()),
                    is_danger: false,
                },
                SearchResultAction {
                    id: "act.danger".into(),
                    label: "危险操作".into(),
                    command_id: "plugin.danger".into(),
                    payload: None,
                    is_danger: true,
                },
            ],
        }
    }

    #[test]
    fn legacy_search_result_without_placement_or_actions_uses_defaults() {
        let legacy = serde_json::json!({
            "id": "legacy:1",
            "title": "旧条目",
            "subtitle": "兼容测试",
            "kind_label": "应用",
            "icon_key": null,
            "file_entry": null,
            "command_id": null,
            "payload": null,
            "score": 50,
            "is_top_row": false,
            "source_name": "legacy"
        });
        let item: SearchResultItem = serde_json::from_value(legacy).unwrap();
        assert_eq!(item.placement, None);
        assert!(item.secondary_actions.is_empty());

        // Explicit null placement is also accepted and maps to None.
        let explicit_null = serde_json::json!({
            "id": "legacy:2",
            "title": "t",
            "subtitle": "",
            "kind_label": "",
            "score": 0,
            "is_top_row": false,
            "source_name": "s",
            "placement": null
        });
        let item2: SearchResultItem = serde_json::from_value(explicit_null).unwrap();
        assert_eq!(item2.placement, None);
        assert!(item2.secondary_actions.is_empty());
    }

    #[test]
    fn search_result_item_json_round_trips_placement_and_secondary_actions() {
        for (variant, wire_name) in [
            (SearchResultPlacement::Top, "Top"),
            (SearchResultPlacement::Ranked, "Ranked"),
            (SearchResultPlacement::Bottom, "Bottom"),
        ] {
            let mut item = base_item();
            item.placement = Some(variant);
            item.secondary_actions.push(SearchResultAction {
                id: "act.bottom".into(),
                label: "底部".into(),
                command_id: "plugin.bottom".into(),
                payload: None,
                is_danger: false,
            });
            let value = serde_json::to_value(&item).unwrap();
            assert_eq!(value["placement"], wire_name);
            assert_eq!(
                value["secondary_actions"][0]["command_id"],
                "plugin.primary"
            );
            assert_eq!(value["secondary_actions"][1]["is_danger"], true);
            assert_eq!(
                value["secondary_actions"][1]["payload"],
                serde_json::Value::Null
            );

            let decoded: SearchResultItem = serde_json::from_value(value).unwrap();
            assert_eq!(decoded, item);
        }

        // placement=None is skipped in appearance but must round-trip back to None.
        let mut none_item = base_item();
        none_item.placement = None;
        none_item.secondary_actions = Vec::new();
        let json_str = serde_json::to_string(&none_item).unwrap();
        let decoded: SearchResultItem = serde_json::from_str(&json_str).unwrap();
        assert_eq!(decoded, none_item);
    }
}
