//! Declarative contribution types and traits registered through [`crate::ExtensionHost`].

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::file::{FileCategory, FileEntry, FilePredicate};
use crate::hotkey::HotkeySpec;

/// Named host capability domain gated by an active extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HostCapability {
    PreviewPanel,
    AdvancedContextMenu,
}

/// Sorting policy applied to `ActionGroup::Advanced` context-menu actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ContextActionSort {
    #[default]
    Order,
    Source,
    Label,
}

/// Bounded read result returned by [`HostFileReader::read_prefix`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePrefixRead {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// Bounded ranged read result returned by [`HostFileReader::read_chunk`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChunkRead {
    pub bytes: Vec<u8>,
    pub offset: u64,
    pub total_size: u64,
    pub eof: bool,
}

/// Controlled read-only file access exposed to extensions declaring `Permission::FileRead`.
pub trait HostFileReader: Send + Sync {
    /// Returns the regular file's byte length, rejecting directories and special files.
    fn file_size(&self, path: &Path) -> Result<u64>;
    /// Reads at most `max_bytes` from a regular file.
    fn read_prefix(&self, path: &Path, max_bytes: usize) -> Result<FilePrefixRead>;
    /// Reads at most `max_bytes` from a regular file starting at byte `offset`.
    fn read_chunk(&self, path: &Path, offset: u64, max_bytes: usize) -> Result<FileChunkRead>;
}

/// UTF-8 safe text slice returned by [`ChunkedTextSource::read_chunk`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextChunk {
    pub text: String,
    pub start_offset: u64,
    pub next_offset: u64,
    pub total_size: u64,
    pub eof: bool,
}

/// On-demand chunked text stream for large file previews.
pub trait ChunkedTextSource: Send + Sync {
    fn total_size(&self) -> u64;
    fn language(&self) -> Option<&str>;
    fn read_chunk(&self, byte_offset: u64, max_bytes: usize) -> Result<TextChunk>;
}

/// Controlled thumbnail extraction service exposed to extensions declaring `Permission::FileRead`.
pub trait HostThumbnailProvider: Send + Sync {
    /// Returns PNG-encoded thumbnail bytes capped at `size_px`, or `Ok(None)` if unavailable.
    fn thumbnail_png(&self, path: &Path, size_px: u32) -> Result<Option<Vec<u8>>>;
}

/// Controlled user-facing status feedback sink for active extensions.
pub trait HostNotifier: Send + Sync {
    fn notify(&self, message: &str);
}

/// Controlled host clipboard service exposed to extensions declaring `ClipboardWrite`.
pub trait HostClipboard: Send + Sync {
    fn write_text(&self, text: &str) -> Result<()>;
}

/// Execution handler backing a registered command.
pub trait CommandHandler: Send + Sync {
    fn execute(&self, payload: Option<&str>) -> Result<()>;
}

/// Command contribution registered by an extension.
#[derive(Clone)]
pub struct CommandContribution {
    pub id: String,
    pub title: String,
    pub description: String,
    pub handler: Arc<dyn CommandHandler>,
}

impl fmt::Debug for CommandContribution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandContribution")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("description", &self.description)
            .finish_non_exhaustive()
    }
}

/// Global hotkey contribution bound to a command ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyContribution {
    pub id: String,
    pub command_id: String,
    pub default_hotkey: HotkeySpec,
    pub description: String,
}

/// Search request passed to registered [`SearchProvider`] implementations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub text: String,
    pub category: FileCategory,
    pub limit: usize,
}

/// Result row emitted by a [`SearchProvider`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub kind_label: String,
    pub icon_key: Option<String>,
    pub file_entry: Option<FileEntry>,
    pub command_id: Option<String>,
    pub payload: Option<String>,
    pub score: i64,
    pub is_top_row: bool,
    pub source_name: String,
}

/// Dynamic search result provider (e.g. calculator or custom commands).
pub trait SearchProvider: Send + Sync {
    fn id(&self) -> &str;
    fn priority(&self) -> i32;
    fn query(&self, query: &SearchQuery) -> Vec<SearchResultItem>;
}

/// Section placement for file context-menu actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionGroup {
    Core,
    Advanced,
}

/// File context-menu action bound to a command ID and file predicate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextActionContribution {
    pub id: String,
    pub command_id: String,
    pub label: String,
    pub group: ActionGroup,
    pub source_name: String,
    pub predicate: FilePredicate,
    pub order: i32,
}

/// Host-owned policy governing `ActionGroup::Advanced` context-menu presentation.
///
/// Actions are always grouped by plugin name with submenus; pinned actions float flat
/// to the top of the Advanced section, and `sort_mode` controls intra-plugin ordering.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextMenuPolicy {
    pub pinned_action_ids: Vec<String>,
    pub sort_mode: ContextActionSort,
}

/// Context-menu action enriched with owning extension metadata and pin state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedContextAction {
    pub action: ContextActionContribution,
    pub extension_id: String,
    pub extension_name: String,
    pub pinned: bool,
}

/// Unified hotkey slot view merging active bindings and disabled plugins' declared slots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeySlotInfo {
    pub id: String,
    pub extension_id: String,
    pub extension_name: String,
    pub extension_enabled: bool,
    pub command_id: String,
    pub label: String,
    pub current: HotkeySpec,
    pub default: HotkeySpec,
    pub conflict_with: Option<String>,
}

/// Summary of contributions and host capabilities currently owned by an extension.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginContributionSummary {
    pub commands: Vec<(String, String)>,
    pub search_providers: Vec<(String, i32)>,
    pub context_actions: Vec<(String, String, ActionGroup)>,
    pub preview_providers: Vec<(String, i32, Vec<String>)>,
    pub capabilities: Vec<HostCapability>,
}

/// Metadata describing a static preview provider or custom preview view candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewProviderInfo {
    pub id: String,
    pub extension_id: String,
    pub extension_name: String,
    pub priority: i32,
    pub supported_extensions: Vec<String>,
}

/// Payload rendered by the file preview panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreviewContent {
    Text {
        text: String,
        language: Option<String>,
    },
    Markdown(String),
    ImagePath(String),
    Image {
        path: String,
        width: Option<u32>,
        height: Option<u32>,
    },
    ImageThumbnail {
        png_bytes: Vec<u8>,
        width: Option<u32>,
        height: Option<u32>,
        path: String,
    },
    MetadataOnly,
}

/// File preview content provider.
pub trait PreviewProvider: Send + Sync {
    fn id(&self) -> &str;
    /// Resolution priority when multiple providers match (higher wins; defaults to `0`).
    fn priority(&self) -> i32 {
        0
    }
    fn supports(&self, entry: &FileEntry) -> bool;
    /// Specificity tier used before `priority` during winner resolution.
    ///
    /// Convention: `0 = generic`, `10 = category`, `20 = exact extension`.
    fn supports_specificity(&self, entry: &FileEntry) -> Option<u8> {
        self.supports(entry).then_some(10)
    }
    /// Lowercase file extensions (without leading dot) explicitly supported by this provider.
    fn supported_extensions(&self) -> Vec<String> {
        Vec::new()
    }
    /// Opens an incremental text stream for large files, or `Ok(None)` if unsupported.
    fn open_text_stream(&self, _entry: &FileEntry) -> Result<Option<Arc<dyn ChunkedTextSource>>> {
        Ok(None)
    }
    fn preview(&self, entry: &FileEntry) -> Result<PreviewContent>;
}

/// Quick action entry contributed to the system tray popover.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayEntryContribution {
    pub id: String,
    pub command_id: String,
    pub label: String,
    pub hotkey_hint: Option<String>,
    pub order: i32,
}

/// Control variant and default value for a legacy declarative setting field.
///
/// Note: Plugins with custom settings UI should register a `SettingsPanelFactory` via
/// `nianlai-ui-sdk`; the host no longer auto-generates forms from these descriptors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettingFieldKind {
    Toggle {
        default: bool,
    },
    Number {
        default: i64,
        min: i64,
        max: i64,
    },
    Text {
        default: String,
        placeholder: String,
    },
    Select {
        default: String,
        options: Vec<(String, String)>,
    },
    Hotkey {
        default: Option<HotkeySpec>,
    },
}

/// Legacy declarative setting item retained for SDK compatibility.
///
/// Note: Plugins with custom settings UI should register a `SettingsPanelFactory` via
/// `nianlai-ui-sdk`; the host no longer auto-generates forms from these descriptors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingField {
    pub key: String,
    pub label: String,
    pub description: String,
    pub kind: SettingFieldKind,
}
