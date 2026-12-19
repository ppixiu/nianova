//! Declarative contribution types and traits registered through [`crate::ExtensionHost`].

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::file::{FileCategory, FileEntry, FilePredicate};
use crate::hotkey::HotkeySpec;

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

/// Payload rendered by the file preview panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreviewContent {
    Text {
        text: String,
        language: Option<String>,
    },
    Markdown(String),
    ImagePath(String),
    MetadataOnly,
}

/// File preview content provider.
pub trait PreviewProvider: Send + Sync {
    fn id(&self) -> &str;
    fn supports(&self, entry: &FileEntry) -> bool;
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

/// Control variant and default value for a declarative setting field.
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

/// Declarative setting item rendered automatically in the settings window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingField {
    pub key: String,
    pub label: String,
    pub description: String,
    pub kind: SettingFieldKind,
}
