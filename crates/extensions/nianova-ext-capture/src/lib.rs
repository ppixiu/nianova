//! Screenshot and desktop image pinning extension.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nianova_ext_sdk::{
    ActionGroup, CommandContribution, CommandHandler, ContextActionContribution, EXT_API_VERSION,
    ExtensionHost, ExtensionKind, ExtensionManifest, FilePredicate, HostClipboard,
    HostFileExporter, HostFileReader, HostNotifier, HostOcr, HostScreenCapture, HotkeyContribution,
    HotkeySpec, NianovaExtension, OCR_ENGINE_SYSTEM, OCR_LANGUAGE_AUTO, Permission, Result,
    TrayEntryContribution,
};
use parking_lot::RwLock;

mod compose;
mod editor;
mod ocr_text;
mod stitch;

#[cfg(feature = "ui-gpui")]
mod scroll;

#[cfg(feature = "ui-gpui")]
mod ocr_window;
#[cfg(feature = "ui-gpui")]
mod overlay;
#[cfg(feature = "ui-gpui")]
mod pin;
#[cfg(feature = "ui-gpui")]
pub mod ui;

pub use compose::{
    AnnotationLayer, CaptureImage, compose_png, crop_for_ocr, decode_png_for_ocr, load_image_png,
    render_annotation_layer,
};
pub use editor::{
    ANNOTATION_COLORS, Annotation, DEFAULT_ANNOTATION_COLOR, Editor, MOSAIC_BLOCK_PRESETS,
    RectFill, STROKE_WIDTH_PRESETS, SelectionHandle, TEXT_SIZE_PRESETS, ToolOptions,
    move_selection, resize_selection, selection_from_drag,
};
pub use ocr_text::merge_line_breaks;
pub use stitch::{ScrollStitcher, StitchStep};

pub const EXT_CAPTURE_ID: &str = "official.capture";
pub const CMD_CAPTURE_START: &str = "official.capture.start";
pub const CMD_CAPTURE_PIN: &str = "official.capture.pin";
pub const CMD_CAPTURE_PIN_IMAGE: &str = "official.capture.pin_image";
pub const HOTKEY_CAPTURE_START: &str = "official.capture.start_hotkey";
pub const HOTKEY_CAPTURE_PIN: &str = "official.capture.pin_hotkey";
pub const TRAY_CAPTURE_ENTRY: &str = "official.capture.tray";
pub const ACTION_CAPTURE_PIN_IMAGE: &str = "official.capture.pin_image_action";
pub const SETTING_HIDE_OWN_WINDOWS_KEY: &str = "hide_own_windows";
pub const SETTING_LONG_CAPTURE_MODE_KEY: &str = "long_capture_mode";
pub const SETTING_OCR_ENGINE_KEY: &str = "ocr_engine";
pub const SETTING_OCR_LANGUAGE_KEY: &str = "ocr_language";
pub const SETTING_OCR_AUTO_COPY_KEY: &str = "ocr_auto_copy";

const DISPLAY_NAME: &str = "截图编辑贴图";
const DEFAULT_START_HOTKEY: &str = "Alt+A";
const DEFAULT_PIN_HOTKEY: &str = "Alt+P";
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico"];

/// Initial scrolling mode for a long capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LongCaptureMode {
    #[default]
    Automatic,
    Manual,
}

impl LongCaptureMode {
    pub fn as_setting_str(self) -> &'static str {
        match self {
            Self::Automatic => "auto",
            Self::Manual => "manual",
        }
    }

    pub fn from_setting_str(value: &str) -> Self {
        match value {
            "manual" => Self::Manual,
            _ => Self::Automatic,
        }
    }
}

/// Persisted user configuration for the capture extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureConfig {
    /// When `true`, exclude/hide Nianova's own windows from desktop capture frames.
    /// Defaults to `false` so pressing the screenshot hotkey freezes the screen as-is without
    /// Nianova windows disappearing from the frozen view.
    pub hide_own_windows: bool,
    /// Default scrolling mode for new long captures.
    pub long_capture_mode: LongCaptureMode,
    /// Default OCR engine identifier used for recognition.
    pub ocr_engine: String,
    /// Default OCR language tag used for recognition.
    pub ocr_language: String,
    /// When `true`, automatically copy recognized text to the clipboard on success.
    pub ocr_auto_copy: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            hide_own_windows: false,
            long_capture_mode: LongCaptureMode::Automatic,
            ocr_engine: OCR_ENGINE_SYSTEM.to_owned(),
            ocr_language: OCR_LANGUAGE_AUTO.to_owned(),
            ocr_auto_copy: false,
        }
    }
}

impl CaptureConfig {
    fn load(host: &dyn ExtensionHost) -> Self {
        let hide_own_windows = host
            .storage()
            .get_setting_json(SETTING_HIDE_OWN_WINDOWS_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let long_capture_mode = host
            .storage()
            .get_setting_json(SETTING_LONG_CAPTURE_MODE_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.as_str().map(LongCaptureMode::from_setting_str))
            .unwrap_or_default();
        let ocr_engine = host
            .storage()
            .get_setting_json(SETTING_OCR_ENGINE_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| OCR_ENGINE_SYSTEM.to_owned());
        let ocr_language = host
            .storage()
            .get_setting_json(SETTING_OCR_LANGUAGE_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| OCR_LANGUAGE_AUTO.to_owned());
        let ocr_auto_copy = host
            .storage()
            .get_setting_json(SETTING_OCR_AUTO_COPY_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        Self {
            hide_own_windows,
            long_capture_mode,
            ocr_engine,
            ocr_language,
            ocr_auto_copy,
        }
    }
}

/// A capture extension's host capabilities for one activation.
pub struct CaptureRuntime {
    active: AtomicBool,
    pub screen_capture: Arc<dyn HostScreenCapture>,
    pub clipboard: Arc<dyn HostClipboard>,
    pub file_reader: Arc<dyn HostFileReader>,
    pub file_exporter: Arc<dyn HostFileExporter>,
    pub notifier: Arc<dyn HostNotifier>,
    pub ocr: Arc<dyn HostOcr>,
}

impl CaptureRuntime {
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

/// Shared activation state for the window factories contributed by Capture.
#[derive(Default)]
pub struct CaptureService {
    runtime: RwLock<Option<Arc<CaptureRuntime>>>,
    config: RwLock<CaptureConfig>,
}

impl CaptureService {
    pub fn runtime(&self) -> Option<Arc<CaptureRuntime>> {
        self.runtime.read().clone()
    }

    pub fn config(&self) -> CaptureConfig {
        self.config.read().clone()
    }

    pub fn hide_own_windows(&self) -> bool {
        self.config.read().hide_own_windows
    }

    pub fn long_capture_mode(&self) -> LongCaptureMode {
        self.config.read().long_capture_mode
    }
}

/// The official screenshot editor and desktop image pinning extension.
pub struct CaptureExtension {
    manifest: ExtensionManifest,
    service: Arc<CaptureService>,
}

impl Default for CaptureExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureExtension {
    pub fn new() -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_CAPTURE_ID.into(),
                display_name: DISPLAY_NAME.into(),
                version: "1.0.0".into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialFeature,
                description: "跨屏截取并标注画面，支持保存、复制与贴图。".into(),
                icon_key: Some("capture".into()),
                permissions: vec![
                    Permission::ScreenCapture,
                    Permission::Ocr,
                    Permission::ClipboardWrite,
                    Permission::FileRead,
                    Permission::FileOps,
                    Permission::GlobalHotkey,
                    Permission::Storage,
                ],
                can_disable: true,
                default_enabled: true,
            },
            service: Arc::new(CaptureService::default()),
        }
    }

    pub fn service(&self) -> Arc<CaptureService> {
        Arc::clone(&self.service)
    }
}

/// The UI host executes the window contribution before falling back to this handler.
struct CaptureFallbackHandler;

impl CommandHandler for CaptureFallbackHandler {
    fn execute(&self, _payload: Option<&str>) -> Result<()> {
        Ok(())
    }
}

impl NianovaExtension for CaptureExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn declared_hotkeys(&self) -> Vec<HotkeyContribution> {
        [
            (
                HOTKEY_CAPTURE_START,
                CMD_CAPTURE_START,
                DEFAULT_START_HOTKEY,
                "开始截图",
            ),
            (
                HOTKEY_CAPTURE_PIN,
                CMD_CAPTURE_PIN,
                DEFAULT_PIN_HOTKEY,
                "贴图到桌面",
            ),
        ]
        .into_iter()
        .map(|(id, command, key, description)| HotkeyContribution {
            id: id.into(),
            command_id: command.into(),
            default_hotkey: HotkeySpec::parse(key).expect("capture default hotkeys are valid"),
            description: description.into(),
        })
        .collect()
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        *self.service.config.write() = CaptureConfig::load(host);
        let screen_capture = host.screen_capture()?;
        let clipboard = host.clipboard()?;
        let file_reader = host.file_reader()?;
        let file_exporter = host.file_exporter()?;
        let notifier = host.notifier();
        let ocr = host.ocr()?;

        for (id, title, description) in [
            (CMD_CAPTURE_START, "开始截图", "选取、标注或导出桌面区域"),
            (CMD_CAPTURE_PIN, "贴图到桌面", "把截图选区贴在桌面上"),
            (CMD_CAPTURE_PIN_IMAGE, "贴图到桌面", "将图片文件贴在桌面上"),
        ] {
            host.register_command(CommandContribution {
                id: id.into(),
                title: title.into(),
                description: description.into(),
                handler: Arc::new(CaptureFallbackHandler),
            })?;
        }
        host.register_context_action(ContextActionContribution {
            id: ACTION_CAPTURE_PIN_IMAGE.into(),
            command_id: CMD_CAPTURE_PIN_IMAGE.into(),
            label: "贴图到桌面".into(),
            group: ActionGroup::Advanced,
            source_name: DISPLAY_NAME.into(),
            predicate: FilePredicate::Extensions(
                IMAGE_EXTENSIONS
                    .iter()
                    .map(|extension| (*extension).into())
                    .collect(),
            ),
            order: 30,
        })?;
        host.register_tray_entry(TrayEntryContribution {
            id: TRAY_CAPTURE_ENTRY.into(),
            command_id: CMD_CAPTURE_START.into(),
            label: "截图".into(),
            hotkey_hint: Some(DEFAULT_START_HOTKEY.into()),
            order: 20,
        })?;
        for hotkey in self.declared_hotkeys() {
            host.register_hotkey(hotkey)?;
        }

        *self.service.runtime.write() = Some(Arc::new(CaptureRuntime {
            active: AtomicBool::new(true),
            screen_capture,
            clipboard,
            file_reader,
            file_exporter,
            notifier,
            ocr,
        }));
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {
        let mut runtime = self.service.runtime.write();
        if let Some(active) = runtime.as_ref() {
            active.active.store(false, Ordering::Release);
        }
        *runtime = None;
        drop(runtime);
        compose::release_font_cache();
    }

    fn on_settings_changed(&self, host: &dyn ExtensionHost) {
        *self.service.config.write() = CaptureConfig::load(host);
    }
}

#[cfg(test)]
mod tests;
