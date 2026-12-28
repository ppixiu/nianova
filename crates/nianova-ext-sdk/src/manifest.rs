//! Extension manifest metadata, categories, permissions, and API versioning.

use serde::{Deserialize, Serialize};

use crate::error::{NianovaError, Result};
use crate::validation::validate_namespaced_id;

/// Current major contract version validated by the host on extension load.
pub const EXT_API_VERSION: u32 = 1;

/// Classification of an extension or built-in module.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExtensionKind {
    Core,
    OfficialFeature,
    OfficialExtension,
    ThirdParty,
}

impl ExtensionKind {
    /// Human-readable Chinese label for settings and module cards.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Core => "核心",
            Self::OfficialFeature => "官方功能",
            Self::OfficialExtension => "官方插件",
            Self::ThirdParty => "第三方插件",
        }
    }
}

/// Capabilities declared by an extension and checked by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Permission {
    FileIndex,
    FileRead,
    FileOps,
    ScreenCapture,
    ClipboardRead,
    ClipboardWrite,
    GlobalHotkey,
    AutoLaunch,
    Storage,
    Ocr,
}

impl Permission {
    /// Human-readable Chinese label for permission summaries.
    pub fn label(&self) -> &'static str {
        match self {
            Self::FileIndex => "文件索引",
            Self::FileRead => "读取文件内容",
            Self::FileOps => "文件操作",
            Self::ScreenCapture => "屏幕截图",
            Self::ClipboardRead => "读取剪贴板",
            Self::ClipboardWrite => "写入剪贴板",
            Self::GlobalHotkey => "全局快捷键",
            Self::AutoLaunch => "开机自启动",
            Self::Storage => "本地存储",
            Self::Ocr => "文字识别 (OCR)",
        }
    }
}

/// Declarative metadata describing an extension.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    pub id: String,
    pub display_name: String,
    pub version: String,
    pub api_version: u32,
    pub kind: ExtensionKind,
    pub description: String,
    pub icon_key: Option<String>,
    pub permissions: Vec<Permission>,
    pub can_disable: bool,
    pub default_enabled: bool,
}

impl ExtensionManifest {
    /// Validates API compatibility, identifier format, required fields, and
    /// core-extension invariants.
    pub fn validate(&self) -> Result<()> {
        if self.api_version != EXT_API_VERSION {
            return Err(NianovaError::IncompatibleApiVersion {
                expected: EXT_API_VERSION,
                actual: self.api_version,
            });
        }
        validate_namespaced_id(&self.id)?;
        if self.display_name.trim().is_empty() {
            return Err(NianovaError::InvalidInput(
                "manifest display_name cannot be empty".into(),
            ));
        }
        if self.version.trim().is_empty() {
            return Err(NianovaError::InvalidInput(
                "manifest version cannot be empty".into(),
            ));
        }
        if self.kind == ExtensionKind::Core && (self.can_disable || !self.default_enabled) {
            return Err(NianovaError::InvalidInput(
                "core extension must have can_disable = false and default_enabled = true".into(),
            ));
        }
        Ok(())
    }
}
