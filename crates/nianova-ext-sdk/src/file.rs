//! File metadata value types, categories, and matching predicates.

use serde::{Deserialize, Serialize};

/// High-level file category used for search filters and UI badges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileCategory {
    All,
    App,
    Document,
    Image,
    Video,
    Audio,
    Code,
    Archive,
    Folder,
    Other,
}

const ALL_FILTERS: &[FileCategory] = &[
    FileCategory::All,
    FileCategory::App,
    FileCategory::Document,
    FileCategory::Image,
    FileCategory::Video,
    FileCategory::Audio,
    FileCategory::Code,
    FileCategory::Archive,
    FileCategory::Folder,
    FileCategory::Other,
];

impl FileCategory {
    /// Human-readable Chinese label for category filters and result badges.
    pub fn label(&self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::App => "应用",
            Self::Document => "文档",
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Code => "代码",
            Self::Archive => "压缩包",
            Self::Folder => "文件夹",
            Self::Other => "其他",
        }
    }

    /// Returns all category filters in display order.
    pub fn all_filters() -> &'static [FileCategory] {
        ALL_FILTERS
    }

    /// Classifies an entry from its extension (with or without leading dot) and directory flag.
    pub fn from_extension(ext: &str, is_dir: bool) -> FileCategory {
        if is_dir {
            return Self::Folder;
        }
        let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match normalized.as_str() {
            "exe" | "lnk" | "msi" | "appx" | "msix" | "bat" | "cmd" | "url" | "app" | "desktop" => {
                Self::App
            }
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md"
            | "markdown" | "rtf" | "csv" | "odt" | "ods" | "odp" | "epub" | "wps" | "et"
            | "dps" => Self::Document,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
            | "heic" | "heif" | "avif" | "raw" | "psd" => Self::Image,
            "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg" => {
                Self::Video
            }
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "ape" => Self::Audio,
            "rs" | "toml" | "json" | "yaml" | "yml" | "xml" | "html" | "htm" | "css" | "scss"
            | "less" | "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "py" | "pyi" | "go"
            | "java" | "kt" | "kts" | "c" | "h" | "cpp" | "hpp" | "cc" | "cxx" | "cs" | "rb"
            | "php" | "swift" | "sql" | "sh" | "bash" | "zsh" | "ps1" | "psm1" | "lua" | "zig"
            | "ini" | "cfg" | "conf" | "lock" | "vue" | "svelte" | "gradle" | "makefile"
            | "dockerfile" => Self::Code,
            "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "iso" | "cab" => {
                Self::Archive
            }
            _ => Self::Other,
        }
    }
}

/// Serializable file or directory record exchanged across SDK boundaries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub parent_dir: String,
    pub extension: String,
    pub category: FileCategory,
    pub size_bytes: u64,
    pub modified_ts: i64,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub is_system: bool,
}

/// Predicate controlling which file entries a context action applies to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilePredicate {
    Any,
    FileOnly,
    DirOnly,
    Extensions(Vec<String>),
    Categories(Vec<FileCategory>),
}

impl FilePredicate {
    /// Returns `true` when `entry` satisfies this predicate.
    ///
    /// Extension matching ignores leading dots and ASCII casing, and never matches directories.
    pub fn matches(&self, entry: &FileEntry) -> bool {
        match self {
            Self::Any => true,
            Self::FileOnly => !entry.is_dir,
            Self::DirOnly => entry.is_dir,
            Self::Extensions(exts) => {
                if entry.is_dir {
                    return false;
                }
                let entry_ext = entry.extension.trim().trim_start_matches('.');
                if entry_ext.is_empty() {
                    return false;
                }
                exts.iter().any(|candidate| {
                    let normalized = candidate.trim().trim_start_matches('.');
                    !normalized.is_empty() && normalized.eq_ignore_ascii_case(entry_ext)
                })
            }
            Self::Categories(cats) => cats
                .iter()
                .any(|cat| *cat == FileCategory::All || *cat == entry.category),
        }
    }
}
