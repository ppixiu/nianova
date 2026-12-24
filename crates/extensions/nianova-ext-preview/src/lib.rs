//! Built-in simple file preview extension for Nianova.
//!
//! Only handles common lightweight formats (plain text, code, Markdown, and
//! simple raster images). Complex formats such as Office documents, PDF, video,
//! audio, archives, and RAW/PSD/SVG are intentionally left unsupported so other
//! extensions can add them cleanly via [`PreviewProvider`].

pub mod formats;
pub mod image_meta;
pub mod text_reader;
#[cfg(feature = "ui-gpui")]
pub mod ui;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use nianova_ext_sdk::{
    ChunkedTextSource, EXT_API_VERSION, ExtensionHost, ExtensionKind, ExtensionManifest, FileEntry,
    HostCapability, HostFileReader, HostThumbnailProvider, NianovaExtension, Permission,
    PreviewContent, PreviewProvider, Result,
};

use crate::formats::{
    IMAGE_EXTENSIONS, MARKDOWN_EXTENSIONS, SimpleFormatKind, TEXT_EXTENSIONS,
    classify_with_specificity, owned_extensions,
};
use crate::image_meta::read_image_dimensions;
use crate::text_reader::{
    TextReadOutcome, format_preview_text, open_text_stream, read_text_prefix,
};

pub const EXT_PREVIEW_ID: &str = "official.preview";
pub const PREVIEW_TEXT_ID: &str = "official.preview.text";
pub const PREVIEW_MARKDOWN_ID: &str = "official.preview.markdown";
pub const PREVIEW_IMAGE_ID: &str = "official.preview.image";

pub(crate) const SETTING_MAX_TEXT_KB: &str = "max_text_kb";
pub(crate) const SETTING_MAX_IMAGE_MB: &str = "max_image_mb";
pub(crate) const DEFAULT_MAX_TEXT_KB: u64 = 128;
pub(crate) const MIN_MAX_TEXT_KB: i64 = 16;
pub(crate) const MAX_MAX_TEXT_KB: i64 = 1024;
pub(crate) const DEFAULT_MAX_IMAGE_MB: u64 = 20;
pub(crate) const MIN_MAX_IMAGE_MB: i64 = 1;
pub(crate) const MAX_MAX_IMAGE_MB: i64 = 100;

const IMAGE_THUMBNAIL_PX: u32 = 512;
const SMALL_IMAGE_FALLBACK_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
struct PreviewConfig {
    max_text_kb: u64,
    max_image_mb: u64,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            max_text_kb: DEFAULT_MAX_TEXT_KB,
            max_image_mb: DEFAULT_MAX_IMAGE_MB,
        }
    }
}

impl PreviewConfig {
    fn load(host: &dyn ExtensionHost) -> Self {
        let storage = host.storage();
        let max_text_kb = storage
            .get_setting_json(SETTING_MAX_TEXT_KB)
            .ok()
            .flatten()
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(MIN_MAX_TEXT_KB, MAX_MAX_TEXT_KB) as u64)
            .unwrap_or(DEFAULT_MAX_TEXT_KB);
        let max_image_mb = storage
            .get_setting_json(SETTING_MAX_IMAGE_MB)
            .ok()
            .flatten()
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(MIN_MAX_IMAGE_MB, MAX_MAX_IMAGE_MB) as u64)
            .unwrap_or(DEFAULT_MAX_IMAGE_MB);
        Self {
            max_text_kb,
            max_image_mb,
        }
    }

    fn max_text_bytes(self) -> usize {
        (self.max_text_kb as usize).saturating_mul(1024)
    }

    fn max_image_bytes(self) -> u64 {
        self.max_image_mb.saturating_mul(1024 * 1024)
    }
}

struct SimpleTextPreviewProvider {
    config: Arc<RwLock<PreviewConfig>>,
    reader: Arc<dyn HostFileReader>,
}

impl PreviewProvider for SimpleTextPreviewProvider {
    fn id(&self) -> &str {
        PREVIEW_TEXT_ID
    }

    fn priority(&self) -> i32 {
        0
    }

    fn supports(&self, entry: &FileEntry) -> bool {
        self.supports_specificity(entry).is_some()
    }

    fn supports_specificity(&self, entry: &FileEntry) -> Option<u8> {
        match classify_with_specificity(entry)? {
            (SimpleFormatKind::Text { .. }, spec) => Some(spec),
            _ => None,
        }
    }

    fn supported_extensions(&self) -> Vec<String> {
        owned_extensions(TEXT_EXTENSIONS)
    }

    fn open_text_stream(&self, entry: &FileEntry) -> Result<Option<Arc<dyn ChunkedTextSource>>> {
        let language = match classify_with_specificity(entry) {
            Some((SimpleFormatKind::Text { language }, _)) => language.map(str::to_owned),
            _ => return Ok(None),
        };
        Ok(open_text_stream(
            Arc::clone(&self.reader),
            PathBuf::from(&entry.path),
            language,
        )?
        .map(|src| Arc::new(src) as Arc<dyn ChunkedTextSource>))
    }

    fn preview(&self, entry: &FileEntry) -> Result<PreviewContent> {
        let cfg = *self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let language = match classify_with_specificity(entry) {
            Some((SimpleFormatKind::Text { language }, _)) => language.map(str::to_owned),
            _ => None,
        };
        match read_text_prefix(
            self.reader.as_ref(),
            Path::new(&entry.path),
            cfg.max_text_bytes(),
        )? {
            TextReadOutcome::Text { text, truncated } => Ok(PreviewContent::Text {
                text: format_preview_text(text, truncated, cfg.max_text_kb),
                language,
            }),
            TextReadOutcome::Binary => Ok(PreviewContent::MetadataOnly),
        }
    }
}

struct SimpleMarkdownPreviewProvider {
    config: Arc<RwLock<PreviewConfig>>,
    reader: Arc<dyn HostFileReader>,
}

impl PreviewProvider for SimpleMarkdownPreviewProvider {
    fn id(&self) -> &str {
        PREVIEW_MARKDOWN_ID
    }

    fn priority(&self) -> i32 {
        0
    }

    fn supports(&self, entry: &FileEntry) -> bool {
        self.supports_specificity(entry).is_some()
    }

    fn supports_specificity(&self, entry: &FileEntry) -> Option<u8> {
        match classify_with_specificity(entry)? {
            (SimpleFormatKind::Markdown, spec) => Some(spec),
            _ => None,
        }
    }

    fn supported_extensions(&self) -> Vec<String> {
        owned_extensions(MARKDOWN_EXTENSIONS)
    }

    fn open_text_stream(&self, entry: &FileEntry) -> Result<Option<Arc<dyn ChunkedTextSource>>> {
        if self.supports_specificity(entry).is_none() {
            return Ok(None);
        }
        Ok(open_text_stream(
            Arc::clone(&self.reader),
            PathBuf::from(&entry.path),
            Some("Markdown".to_owned()),
        )?
        .map(|src| Arc::new(src) as Arc<dyn ChunkedTextSource>))
    }

    fn preview(&self, entry: &FileEntry) -> Result<PreviewContent> {
        let cfg = *self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match read_text_prefix(
            self.reader.as_ref(),
            Path::new(&entry.path),
            cfg.max_text_bytes(),
        )? {
            TextReadOutcome::Text { text, truncated } => Ok(PreviewContent::Markdown(
                format_preview_text(text, truncated, cfg.max_text_kb),
            )),
            TextReadOutcome::Binary => Ok(PreviewContent::MetadataOnly),
        }
    }
}

struct SimpleImagePreviewProvider {
    config: Arc<RwLock<PreviewConfig>>,
    reader: Arc<dyn HostFileReader>,
    thumbnails: Arc<dyn HostThumbnailProvider>,
}

impl PreviewProvider for SimpleImagePreviewProvider {
    fn id(&self) -> &str {
        PREVIEW_IMAGE_ID
    }

    fn priority(&self) -> i32 {
        0
    }

    fn supports(&self, entry: &FileEntry) -> bool {
        self.supports_specificity(entry).is_some()
    }

    fn supports_specificity(&self, entry: &FileEntry) -> Option<u8> {
        match classify_with_specificity(entry)? {
            (SimpleFormatKind::Image, spec) => Some(spec),
            _ => None,
        }
    }

    fn supported_extensions(&self) -> Vec<String> {
        owned_extensions(IMAGE_EXTENSIONS)
    }

    fn preview(&self, entry: &FileEntry) -> Result<PreviewContent> {
        let cfg = *self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path = Path::new(&entry.path);
        let size_bytes = self.reader.file_size(path)?;
        if size_bytes > cfg.max_image_bytes() {
            return Ok(PreviewContent::MetadataOnly);
        }

        let dims = read_image_dimensions(self.reader.as_ref(), path)
            .ok()
            .flatten();
        let width = dims.map(|(w, _)| w);
        let height = dims.map(|(_, h)| h);

        if let Ok(Some(png_bytes)) = self.thumbnails.thumbnail_png(path, IMAGE_THUMBNAIL_PX)
            && !png_bytes.is_empty()
        {
            return Ok(PreviewContent::ImageThumbnail {
                png_bytes,
                width,
                height,
                path: entry.path.clone(),
            });
        }

        if size_bytes <= SMALL_IMAGE_FALLBACK_BYTES {
            Ok(PreviewContent::Image {
                path: entry.path.clone(),
                width,
                height,
            })
        } else {
            Ok(PreviewContent::MetadataOnly)
        }
    }
}

/// Official preview extension for simple text, code, Markdown, and raster image files.
pub struct PreviewExtension {
    manifest: ExtensionManifest,
    config: Arc<RwLock<PreviewConfig>>,
}

impl Default for PreviewExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewExtension {
    pub fn new() -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_PREVIEW_ID.into(),
                display_name: "文件预览".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialExtension,
                description:
                    "选中常规文件即在右侧预览（纯文本、代码、Markdown 与常见图片）；复杂格式留由后续扩展支持。".into(),
                icon_key: Some("preview".into()),
                permissions: vec![Permission::FileRead, Permission::Storage],
                can_disable: true,
                default_enabled: true,
            },
            config: Arc::new(RwLock::new(PreviewConfig::default())),
        }
    }

    fn reload_config(&self, host: &dyn ExtensionHost) {
        let next = PreviewConfig::load(host);
        *self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    }
}

impl NianovaExtension for PreviewExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        self.reload_config(host);
        host.claim_capability(HostCapability::PreviewPanel)?;
        let reader = host.file_reader()?;
        let thumbnails = host.thumbnail_provider()?;
        host.register_preview_provider(Arc::new(SimpleMarkdownPreviewProvider {
            config: Arc::clone(&self.config),
            reader: Arc::clone(&reader),
        }))?;
        host.register_preview_provider(Arc::new(SimpleTextPreviewProvider {
            config: Arc::clone(&self.config),
            reader: Arc::clone(&reader),
        }))?;
        host.register_preview_provider(Arc::new(SimpleImagePreviewProvider {
            config: Arc::clone(&self.config),
            reader,
            thumbnails,
        }))?;
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}

    fn on_settings_changed(&self, host: &dyn ExtensionHost) {
        self.reload_config(host);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::sync::Mutex;

    use nianova_core::{EventBus, ExtensionManager};
    use nianova_ext_sdk::{
        FileCategory, FileChunkRead, FilePrefixRead, HostClipboard, HostNotifier, NianovaError,
    };
    use nianova_store::{AppDataPaths, AppStorage, RunMode, SqliteAppStorage, StorageScope};
    use tempfile::TempDir;

    use crate::formats::{SPECIFICITY_EXACT_EXTENSION, SPECIFICITY_KNOWN_FILENAME};

    use super::*;

    struct NoopClipboard;
    impl HostClipboard for NoopClipboard {
        fn write_text(&self, _text: &str) -> Result<()> {
            Ok(())
        }
    }

    struct NoopNotifier;
    impl HostNotifier for NoopNotifier {
        fn notify(&self, _message: &str) {}
    }

    struct StaticThumbnailProvider(Option<Vec<u8>>);
    impl HostThumbnailProvider for StaticThumbnailProvider {
        fn thumbnail_png(&self, _path: &Path, _size_px: u32) -> Result<Option<Vec<u8>>> {
            Ok(self.0.clone())
        }
    }

    struct InMemoryFileReader {
        bytes: Vec<u8>,
        max_requested: Mutex<usize>,
    }

    impl InMemoryFileReader {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                max_requested: Mutex::new(0),
            }
        }
    }

    impl HostFileReader for InMemoryFileReader {
        fn file_size(&self, _path: &Path) -> Result<u64> {
            Ok(self.bytes.len() as u64)
        }

        fn read_prefix(&self, _path: &Path, max_bytes: usize) -> Result<FilePrefixRead> {
            let len = max_bytes.min(self.bytes.len());
            Ok(FilePrefixRead {
                bytes: self.bytes[..len].to_vec(),
                truncated: self.bytes.len() > max_bytes,
            })
        }

        fn read_chunk(&self, _path: &Path, offset: u64, max_bytes: usize) -> Result<FileChunkRead> {
            let mut max_req = self.max_requested.lock().unwrap();
            *max_req = (*max_req).max(max_bytes);
            drop(max_req);

            let total_size = self.bytes.len() as u64;
            if offset >= total_size || max_bytes == 0 {
                return Ok(FileChunkRead {
                    bytes: Vec::new(),
                    offset,
                    total_size,
                    eof: offset >= total_size,
                });
            }
            let start =
                usize::try_from(offset).map_err(|_| NianovaError::InvalidInput("offset".into()))?;
            let end = start.saturating_add(max_bytes).min(self.bytes.len());
            Ok(FileChunkRead {
                bytes: self.bytes[start..end].to_vec(),
                offset,
                total_size,
                eof: end >= self.bytes.len(),
            })
        }
    }

    fn minimal_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0u8; 24];
        png[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        png
    }

    fn entry_for(path: &Path, is_dir: bool) -> FileEntry {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = if is_dir {
            String::new()
        } else {
            path.extension()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let parent_dir = path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        FileEntry {
            id: 1,
            name,
            path: path.to_string_lossy().into_owned(),
            parent_dir,
            category: FileCategory::from_extension(&ext, is_dir),
            extension: ext,
            size_bytes: 0,
            modified_ts: 0,
            is_dir,
            is_hidden: false,
            is_system: false,
        }
    }

    fn make_manager_with_thumbnails(
        thumbnails: Arc<dyn HostThumbnailProvider>,
    ) -> (TempDir, Arc<SqliteAppStorage>, ExtensionManager) {
        let dir = TempDir::new().unwrap();
        let storage = Arc::new(
            SqliteAppStorage::open(AppDataPaths {
                mode: RunMode::Custom,
                scope: StorageScope::User,
                root: dir.path().to_path_buf(),
            })
            .unwrap(),
        );
        let mut mgr = ExtensionManager::with_full_services(
            Arc::clone(&storage) as Arc<dyn AppStorage>,
            EventBus::new(),
            Arc::new(NoopClipboard),
            Arc::new(NoopNotifier),
            thumbnails,
        );
        mgr.register(Box::new(PreviewExtension::new())).unwrap();
        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
        (dir, storage, mgr)
    }

    fn make_manager() -> (TempDir, Arc<SqliteAppStorage>, ExtensionManager) {
        make_manager_with_thumbnails(Arc::new(StaticThumbnailProvider(None)))
    }

    #[test]
    fn supports_only_simple_formats_and_skips_complex_formats() {
        for simple in [
            "notes.txt",
            "app.log",
            "data.csv",
            "config.ini",
            "README.md",
            "main.rs",
            "Cargo.toml",
            "index.ts",
            "script.py",
            "photo.png",
            "pic.jpg",
            "anim.gif",
            "icon.ico",
            "hero.webp",
            "raw.bmp",
        ] {
            let e = entry_for(Path::new(simple), false);
            assert_eq!(
                classify_with_specificity(&e).map(|(_, spec)| spec),
                Some(SPECIFICITY_EXACT_EXTENSION),
                "expected exact extension specificity 20 for {simple}"
            );
        }

        for known_name in ["Makefile", "Dockerfile", "README", ".gitignore"] {
            let e = entry_for(Path::new(known_name), false);
            assert_eq!(
                classify_with_specificity(&e).map(|(_, spec)| spec),
                Some(SPECIFICITY_KNOWN_FILENAME),
                "expected known filename specificity 15 for {known_name}"
            );
        }

        for complex in [
            "report.pdf",
            "doc.docx",
            "sheet.xlsx",
            "slides.pptx",
            "book.epub",
            "legacy.doc",
            "notes.rtf",
            "movie.mp4",
            "track.mp3",
            "archive.zip",
            "backup.7z",
            "disk.iso",
            "setup.exe",
            "design.psd",
            "camera.raw",
            "iphone.heic",
            "vector.svg",
            "scan.tiff",
            "data.sqlite",
            "unknown.bin",
        ] {
            let e = entry_for(Path::new(complex), false);
            assert_eq!(
                classify_with_specificity(&e),
                None,
                "expected complex format to be skipped: {complex}"
            );
        }

        assert_eq!(
            classify_with_specificity(&entry_for(Path::new("folder.txt"), true)),
            None
        );
    }

    #[test]
    fn providers_report_supported_extensions_and_specificity() {
        let (_dir, _storage, mgr) = make_manager();
        let infos = mgr.preview_provider_infos();
        assert_eq!(infos.len(), 3);

        let text_entry = entry_for(Path::new("main.rs"), false);
        let text_provider = mgr.preview_provider_for(&text_entry).unwrap();
        assert_eq!(text_provider.id(), PREVIEW_TEXT_ID);
        assert_eq!(text_provider.supports_specificity(&text_entry), Some(20));
        assert!(
            text_provider
                .supported_extensions()
                .contains(&"rs".to_owned())
        );

        let makefile_entry = entry_for(Path::new("Makefile"), false);
        assert_eq!(
            text_provider.supports_specificity(&makefile_entry),
            Some(15)
        );
        assert_eq!(
            text_provider.supports_specificity(&entry_for(Path::new("report.pdf"), false)),
            None
        );

        let md_entry = entry_for(Path::new("README.md"), false);
        let md_provider = mgr.preview_provider_for(&md_entry).unwrap();
        assert_eq!(md_provider.id(), PREVIEW_MARKDOWN_ID);
        assert_eq!(md_provider.supports_specificity(&md_entry), Some(20));
        assert!(
            md_provider
                .supported_extensions()
                .contains(&"md".to_owned())
        );

        let img_entry = entry_for(Path::new("photo.png"), false);
        let img_provider = mgr.preview_provider_for(&img_entry).unwrap();
        assert_eq!(img_provider.id(), PREVIEW_IMAGE_ID);
        assert_eq!(img_provider.supports_specificity(&img_entry), Some(20));
        assert!(
            img_provider
                .supported_extensions()
                .contains(&"png".to_owned())
        );
    }

    #[test]
    fn chunked_text_source_reassembles_utf8_chinese_and_utf16_surrogate_pairs() {
        let original = "第一行：中文预览测试😀🚀\n第二行：多字节边界对齐检查\n第三行：结束！\n";
        let utf8_bytes = original.as_bytes().to_vec();

        for chunk_size in [7usize, 10, 11, 16, 32, 64] {
            let reader = Arc::new(InMemoryFileReader::new(utf8_bytes.clone()));
            let source = open_text_stream(
                Arc::clone(&reader) as Arc<dyn HostFileReader>,
                PathBuf::from("demo.txt"),
                Some("Text".into()),
            )
            .unwrap()
            .expect("expected text stream");
            assert_eq!(source.encoding(), text_reader::TextEncoding::Utf8);
            assert_eq!(source.total_size(), utf8_bytes.len() as u64);
            assert_eq!(source.language(), Some("Text"));

            let mut reassembled = String::new();
            let mut offset = 0u64;
            let mut seen_eof = false;
            for _ in 0..1000 {
                let chunk = source.read_chunk(offset, chunk_size).unwrap();
                assert!(
                    chunk.text.len() <= chunk_size,
                    "chunk exceeded max_bytes {chunk_size}: got {}",
                    chunk.text.len()
                );
                assert!(!chunk.text.contains('\u{FFFD}'));
                assert!(chunk.next_offset > offset || chunk.eof);
                reassembled.push_str(&chunk.text);
                offset = chunk.next_offset;
                if chunk.eof {
                    seen_eof = true;
                    break;
                }
            }
            assert!(seen_eof, "failed to reach EOF for chunk_size={chunk_size}");
            assert_eq!(reassembled, original);
            assert!(*reader.max_requested.lock().unwrap() <= 4096.max(chunk_size));

            // Offset past EOF returns empty chunk with eof = true.
            let past = source
                .read_chunk(utf8_bytes.len() as u64 + 100, chunk_size)
                .unwrap();
            assert!(past.text.is_empty());
            assert!(past.eof);
            assert_eq!(past.next_offset, utf8_bytes.len() as u64);
        }

        // Mid-file unaligned offset skips leading UTF-8 continuation bytes cleanly.
        let chinese = "你好世界";
        let mid_reader = Arc::new(InMemoryFileReader::new(chinese.as_bytes().to_vec()));
        let mid_source = open_text_stream(mid_reader, PathBuf::from("cn.txt"), Some("Text".into()))
            .unwrap()
            .unwrap();
        let mid_chunk = mid_source.read_chunk(1, 16).unwrap();
        assert_eq!(mid_chunk.start_offset, 3);
        assert_eq!(mid_chunk.text, "好世界");
        assert!(mid_chunk.eof);

        // UTF-8 with BOM skips BOM at offset 0.
        let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
        bom_bytes.extend_from_slice("测试".as_bytes());
        let bom_reader = Arc::new(InMemoryFileReader::new(bom_bytes));
        let bom_src = open_text_stream(bom_reader, PathBuf::from("bom.txt"), None)
            .unwrap()
            .unwrap();
        assert_eq!(bom_src.encoding(), text_reader::TextEncoding::Utf8Bom);
        let bom_chunk = bom_src.read_chunk(0, 64).unwrap();
        assert_eq!(bom_chunk.start_offset, 3);
        assert_eq!(bom_chunk.text, "测试");
        assert!(bom_chunk.eof);

        // UTF-16LE with CJK + surrogate pair emoji split across chunk boundaries.
        let u16_text = "你😀好\n世🚀界";
        let mut u16_le = vec![0xFF, 0xFE];
        for unit in u16_text.encode_utf16() {
            u16_le.extend_from_slice(&unit.to_le_bytes());
        }
        for chunk_size in [4usize, 6, 8, 10] {
            let reader = Arc::new(InMemoryFileReader::new(u16_le.clone()));
            let src = open_text_stream(reader, PathBuf::from("u16.log"), Some("Log".into()))
                .unwrap()
                .unwrap();
            assert_eq!(src.encoding(), text_reader::TextEncoding::Utf16Le);
            let mut reassembled = String::new();
            let mut offset = 0u64;
            let mut reached_eof = false;
            for _ in 0..1000 {
                let chunk = src.read_chunk(offset, chunk_size).unwrap();
                assert!(!chunk.text.contains('\u{FFFD}'));
                assert!(chunk.next_offset > offset || chunk.eof);
                reassembled.push_str(&chunk.text);
                offset = chunk.next_offset;
                if chunk.eof {
                    reached_eof = true;
                    break;
                }
            }
            assert!(reached_eof);
            assert_eq!(reassembled, u16_text);
        }

        // Binary file containing NUL returns Ok(None).
        let bin_reader = Arc::new(InMemoryFileReader::new(b"hello\0world".to_vec()));
        assert!(
            open_text_stream(bin_reader, PathBuf::from("bin.txt"), None)
                .unwrap()
                .is_none()
        );

        // Empty file returns Ok(None).
        let empty_reader = Arc::new(InMemoryFileReader::new(Vec::new()));
        assert!(
            open_text_stream(empty_reader, PathBuf::from("empty.txt"), None)
                .unwrap()
                .is_none()
        );

        // `max_bytes` is strictly enforced for chunk reads on standard aligned requests.
        let strict_reader = Arc::new(InMemoryFileReader::new(
            "abcdef\n123456\n789012".as_bytes().to_vec(),
        ));
        let strict_src = open_text_stream(
            Arc::clone(&strict_reader) as Arc<dyn HostFileReader>,
            PathBuf::from("strict.txt"),
            None,
        )
        .unwrap()
        .unwrap();
        let chunk = strict_src.read_chunk(0, 10).unwrap();
        assert_eq!(chunk.text, "abcdef\n");
        assert!(chunk.text.len() <= 10);
        assert_eq!(chunk.next_offset, 7);
        assert!(!chunk.eof);
    }

    #[test]
    fn image_provider_prefers_thumbnail_and_gates_large_unthumbnailed_fallback() {
        let fake_thumb = vec![0x89, b'P', b'N', b'G', 1, 2, 3];

        // 1. Thumbnail hit returns ImageThumbnail with parsed header dimensions.
        let (dir_hit, _storage_hit, mgr_hit) = make_manager_with_thumbnails(Arc::new(
            StaticThumbnailProvider(Some(fake_thumb.clone())),
        ));
        let png_path = dir_hit.path().join("thumb_hit.png");
        fs::write(&png_path, minimal_png(640, 480)).unwrap();
        assert_eq!(
            mgr_hit.preview_for(&entry_for(&png_path, false)).unwrap(),
            Some(PreviewContent::ImageThumbnail {
                png_bytes: fake_thumb,
                width: Some(640),
                height: Some(480),
                path: png_path.to_string_lossy().into_owned(),
            })
        );

        // 2. Thumbnail miss on small image (<= 1 MiB) falls back to Image.
        let (dir_miss, _storage_miss, mgr_miss) =
            make_manager_with_thumbnails(Arc::new(StaticThumbnailProvider(None)));
        let small_path = dir_miss.path().join("small.png");
        fs::write(&small_path, minimal_png(128, 64)).unwrap();
        assert_eq!(
            mgr_miss
                .preview_for(&entry_for(&small_path, false))
                .unwrap(),
            Some(PreviewContent::Image {
                path: small_path.to_string_lossy().into_owned(),
                width: Some(128),
                height: Some(64),
            })
        );

        // 3. Thumbnail miss on large image (> 1 MiB) falls back to MetadataOnly.
        let large_path = dir_miss.path().join("large.png");
        let mut large_bytes = minimal_png(4096, 2160);
        large_bytes.resize(1024 * 1024 + 1, 0);
        fs::write(&large_path, large_bytes).unwrap();
        assert_eq!(
            mgr_miss
                .preview_for(&entry_for(&large_path, false))
                .unwrap(),
            Some(PreviewContent::MetadataOnly)
        );
    }

    #[test]
    fn image_dimension_parser_handles_png_gif_bmp_webp_jpeg_and_ico() {
        assert_eq!(
            image_meta::parse_dimensions_from_bytes(&minimal_png(16, 9)),
            Some((16, 9))
        );

        // Minimal GIF89a header (320x240)
        let mut gif = vec![0u8; 10];
        gif[0..6].copy_from_slice(b"GIF89a");
        gif[6..8].copy_from_slice(&320u16.to_le_bytes());
        gif[8..10].copy_from_slice(&240u16.to_le_bytes());
        assert_eq!(
            image_meta::parse_dimensions_from_bytes(&gif),
            Some((320, 240))
        );

        // Minimal top-down BMP (negative height) (640x480)
        let mut bmp = vec![0u8; 26];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&640i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-480i32).to_le_bytes());
        assert_eq!(
            image_meta::parse_dimensions_from_bytes(&bmp),
            Some((640, 480))
        );

        // Minimal WebP VP8X header (1920x1080)
        let mut webp = vec![0u8; 30];
        webp[0..4].copy_from_slice(b"RIFF");
        webp[8..12].copy_from_slice(b"WEBP");
        webp[12..16].copy_from_slice(b"VP8X");
        let w = 1919u32.to_le_bytes();
        let h = 1079u32.to_le_bytes();
        webp[24..27].copy_from_slice(&w[..3]);
        webp[27..30].copy_from_slice(&h[..3]);
        assert_eq!(
            image_meta::parse_dimensions_from_bytes(&webp),
            Some((1920, 1080))
        );

        // Minimal JPEG SOI + SOF0 (800x600)
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x02, 0x58, 0x03, 0x20, 0x03, 0x01, 0x22,
            0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01,
        ];
        assert_eq!(
            image_meta::parse_dimensions_from_bytes(&jpeg),
            Some((800, 600))
        );

        // Minimal ICO with 32x32 and 0x0 (256x256) entries
        let mut ico = vec![0u8; 6 + 32];
        ico[2..4].copy_from_slice(&1u16.to_le_bytes());
        ico[4..6].copy_from_slice(&2u16.to_le_bytes());
        ico[6] = 32;
        ico[7] = 32;
        ico[22] = 0;
        ico[23] = 0;
        assert_eq!(
            image_meta::parse_dimensions_from_bytes(&ico),
            Some((256, 256))
        );
    }

    #[test]
    fn previews_text_code_markdown_image_and_handles_limits_and_disable() {
        let (dir, storage, mut mgr) = make_manager();

        let txt_path = dir.path().join("hello.rs");
        fs::write(&txt_path, "\u{feff}fn main() {}\n").unwrap();
        assert_eq!(
            mgr.preview_for(&entry_for(&txt_path, false)).unwrap(),
            Some(PreviewContent::Text {
                text: "fn main() {}\n".into(),
                language: Some("Rust".into()),
            })
        );

        let empty_path = dir.path().join("empty.txt");
        fs::write(&empty_path, b"").unwrap();
        let empty_entry = entry_for(&empty_path, false);
        assert!(
            mgr.preview_provider_for(&empty_entry)
                .unwrap()
                .open_text_stream(&empty_entry)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            mgr.preview_for(&empty_entry).unwrap(),
            Some(PreviewContent::Text {
                text: String::new(),
                language: Some("Text".into()),
            })
        );

        let md_path = dir.path().join("notes.md");
        fs::write(&md_path, "# 标题\n\n正文").unwrap();
        assert_eq!(
            mgr.preview_for(&entry_for(&md_path, false)).unwrap(),
            Some(PreviewContent::Markdown("# 标题\n\n正文".into()))
        );

        // Binary disguised as .txt falls back to MetadataOnly.
        let bin_path = dir.path().join("fake.txt");
        fs::write(&bin_path, b"abc\0def").unwrap();
        assert_eq!(
            mgr.preview_for(&entry_for(&bin_path, false)).unwrap(),
            Some(PreviewContent::MetadataOnly)
        );

        // UTF-16LE with BOM decodes cleanly.
        let u16_path = dir.path().join("win.log");
        let mut u16_bytes = vec![0xFF, 0xFE];
        for unit in "你好".encode_utf16() {
            u16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&u16_path, u16_bytes).unwrap();
        assert_eq!(
            mgr.preview_for(&entry_for(&u16_path, false)).unwrap(),
            Some(PreviewContent::Text {
                text: "你好".into(),
                language: Some("Log".into()),
            })
        );

        // UTF-8 multi-byte boundary truncation stays valid UTF-8 and marks truncation.
        let long_path = dir.path().join("long.txt");
        let repeated = "测试".repeat(5000);
        fs::write(&long_path, &repeated).unwrap();
        storage
            .for_extension(EXT_PREVIEW_ID)
            .unwrap()
            .set_setting_json(SETTING_MAX_TEXT_KB, serde_json::json!(16))
            .unwrap();
        mgr.notify_settings_changed(EXT_PREVIEW_ID);
        match mgr.preview_for(&entry_for(&long_path, false)).unwrap() {
            Some(PreviewContent::Text { text, language }) => {
                assert_eq!(language.as_deref(), Some("Text"));
                assert!(text.contains("仅预览前 16 KB"));
            }
            other => panic!("unexpected preview outcome: {other:?}"),
        }

        // PNG image returns path and parsed dimensions when un-thumbnailed and <= 1 MiB.
        let png_path = dir.path().join("sample.png");
        fs::write(&png_path, minimal_png(128, 64)).unwrap();
        assert_eq!(
            mgr.preview_for(&entry_for(&png_path, false)).unwrap(),
            Some(PreviewContent::Image {
                path: png_path.to_string_lossy().into_owned(),
                width: Some(128),
                height: Some(64),
            })
        );

        // Complex file returns Ok(None).
        let pdf_path = dir.path().join("report.pdf");
        fs::write(&pdf_path, b"%PDF-1.7").unwrap();
        assert_eq!(mgr.preview_for(&entry_for(&pdf_path, false)).unwrap(), None);

        // Disabling preview suppresses all previews cleanly.
        mgr.set_enabled(EXT_PREVIEW_ID, false).unwrap();
        assert_eq!(mgr.preview_for(&entry_for(&txt_path, false)).unwrap(), None);
    }
}
