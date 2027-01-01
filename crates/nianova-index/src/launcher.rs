use nianova_ext_sdk::{FileCategory, FileEntry, SearchResultItem};

use crate::exclusion::normalize_dir_key;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LauncherApp {
    File {
        entry: FileEntry,
        activity_ts: i64,
    },
    Shell {
        aumid: String,
        display_name: String,
        activity_ts: i64,
        install_dir: Option<String>,
        target_path: Option<String>,
    },
}

impl From<FileEntry> for LauncherApp {
    fn from(entry: FileEntry) -> Self {
        Self::File {
            entry,
            activity_ts: 0,
        }
    }
}

impl LauncherApp {
    pub fn file(&self) -> Option<&FileEntry> {
        match self {
            Self::File { entry, .. } => Some(entry),
            Self::Shell { .. } => None,
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Self::File { entry, .. } => &entry.name,
            Self::Shell { display_name, .. } => display_name,
        }
    }

    pub(crate) fn category(&self) -> FileCategory {
        self.file()
            .map_or(FileCategory::App, |entry| entry.category)
    }

    pub(crate) fn modified_ts(&self) -> i64 {
        self.file().map_or(0, |entry| entry.modified_ts)
    }

    pub(crate) fn activity_ts(&self) -> i64 {
        match self {
            Self::File { activity_ts, .. } | Self::Shell { activity_ts, .. } => *activity_ts,
        }
    }

    pub(crate) fn key(&self) -> String {
        match self {
            Self::File { entry, .. } => normalize_dir_key(&entry.path),
            Self::Shell { aumid, .. } => Self::shell_key(aumid),
        }
    }

    pub fn shell_key(aumid: &str) -> String {
        format!("shell-app:{}", aumid.to_lowercase())
    }

    pub(crate) fn item(&self, score: i64) -> SearchResultItem {
        let file = self.file();
        SearchResultItem {
            id: file.map_or_else(|| self.key(), |entry| format!("app:{}", entry.path)),
            title: self.name().to_owned(),
            subtitle: match self {
                Self::File { entry, .. } => entry.parent_dir.clone(),
                Self::Shell {
                    install_dir,
                    target_path,
                    ..
                } => target_path
                    .as_deref()
                    .and_then(|path| std::path::Path::new(path).parent())
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map(|parent| parent.to_string_lossy().into_owned())
                    .or_else(|| {
                        install_dir
                            .as_deref()
                            .map(str::trim)
                            .filter(|dir| !dir.is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "系统应用".to_owned()),
            },
            kind_label: self.category().label().to_owned(),
            icon_key: None,
            file_entry: file.cloned(),
            command_id: None,
            payload: None,
            score,
            is_top_row: false,
            source_name: "应用程序".into(),
            placement: None,
            secondary_actions: Vec::new(),
        }
    }
}
