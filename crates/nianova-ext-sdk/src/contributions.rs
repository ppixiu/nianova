//! Declarative contribution types and traits registered through [`crate::ExtensionHost`].

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{NianovaError, Result};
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

/// Browser metadata exposed to extensions through [`HostShellLauncher::list_browsers`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledBrowserInfo {
    pub id: String,
    pub name: String,
    pub executable: String,
}

/// Controlled host launcher for shell targets, URLs, and browser discovery.
pub trait HostShellLauncher: Send + Sync {
    fn open_shell_target(&self, target: &str, args: Option<&str>, run_as_admin: bool)
    -> Result<()>;
    fn open_url(&self, url: &str, browser_exe: Option<&str>) -> Result<()>;
    fn list_browsers(&self) -> Vec<InstalledBrowserInfo>;
    fn system_tool_exists(&self, rel_name: &str) -> bool;
}

/// Structured clipboard content exchanged between host and extensions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng {
        png_bytes: Vec<u8>,
        width: u32,
        height: u32,
    },
    Files(Vec<String>),
}

/// Outcome returned when inspecting the current system clipboard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardReadResult {
    Empty,
    SensitiveSkipped,
    Unsupported,
    Content {
        payload: ClipboardPayload,
        sequence: u32,
    },
}

/// RAII subscription handle that cancels a clipboard listener when dropped.
pub struct ClipboardSubscription {
    cancel: Option<Box<dyn FnOnce() + Send>>,
}

impl ClipboardSubscription {
    /// Creates a subscription that invokes `cancel` once when dropped.
    pub fn new(cancel: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
        }
    }

    /// Creates a no-op subscription that does nothing on drop.
    pub fn noop() -> Self {
        Self { cancel: None }
    }
}

impl fmt::Debug for ClipboardSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardSubscription")
            .field("active", &self.cancel.is_some())
            .finish()
    }
}

impl Drop for ClipboardSubscription {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

/// Controlled clipboard change monitor exposed by the host.
pub trait HostClipboardMonitor: Send + Sync {
    /// Subscribes to OS clipboard updates and returns a handle that stops delivery on drop.
    fn subscribe(&self, on_change: Arc<dyn Fn(u32) + Send + Sync>)
    -> Result<ClipboardSubscription>;
}

/// Controlled host clipboard service exposed to extensions declaring `ClipboardRead` or `ClipboardWrite`.
pub trait HostClipboard: Send + Sync {
    fn write_text(&self, text: &str) -> Result<()>;

    /// Writes a typed payload to the clipboard and returns the new OS sequence number when available.
    fn write_payload(&self, payload: &ClipboardPayload) -> Result<u32> {
        match payload {
            ClipboardPayload::Text(text) => {
                self.write_text(text)?;
                Ok(0)
            }
            ClipboardPayload::ImagePng { .. } | ClipboardPayload::Files(_) => Err(
                NianovaError::Platform("clipboard payload unsupported".into()),
            ),
        }
    }

    /// Reads the current clipboard payload while respecting OS privacy hints.
    fn read_current(&self) -> Result<ClipboardReadResult> {
        Ok(ClipboardReadResult::Unsupported)
    }

    /// Returns the current OS clipboard sequence number, or `0` if unavailable.
    fn sequence_number(&self) -> u32 {
        0
    }

    /// Captures the currently focused OS window handle, if supported.
    fn capture_foreground_window(&self) -> Option<isize> {
        None
    }

    /// Attempts to paste into `target_hwnd`, returning `Ok(false)` when blocked or unsupported.
    fn paste_to_target(&self, _target_hwnd: Option<isize>) -> Result<bool> {
        Ok(false)
    }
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

/// Placement bucket controlling where a search result appears in the list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SearchResultPlacement {
    Top,
    #[default]
    Ranked,
    Bottom,
}

/// Secondary context-menu action attached to a search result row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultAction {
    pub id: String,
    pub label: String,
    pub command_id: String,
    pub payload: Option<String>,
    pub is_danger: bool,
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
    #[serde(default)]
    pub placement: Option<SearchResultPlacement>,
    #[serde(default)]
    pub secondary_actions: Vec<SearchResultAction>,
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
/// `nianova-ui-sdk`; the host no longer auto-generates forms from these descriptors.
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
/// `nianova-ui-sdk`; the host no longer auto-generates forms from these descriptors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingField {
    pub key: String,
    pub label: String,
    pub description: String,
    pub kind: SettingFieldKind,
}
