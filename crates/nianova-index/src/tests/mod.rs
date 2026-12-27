use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use nianova_ext_sdk::{FileCategory, FileEntry};
use tempfile::TempDir;

use super::*;

fn rule(id: &str, kind: ExclusionRuleKind, pattern: &str, enabled: bool) -> ExclusionRule {
    ExclusionRule {
        id: id.into(),
        kind,
        pattern: pattern.into(),
        enabled,
        source_pack: None,
    }
}

fn make_entry(path: &str, name: &str, parent_dir: &str, ext: &str, is_dir: bool) -> FileEntry {
    FileEntry {
        id: 0,
        name: name.into(),
        path: path.into(),
        parent_dir: parent_dir.into(),
        extension: ext.into(),
        category: FileCategory::from_extension(ext, is_dir),
        size_bytes: 1024,
        modified_ts: 1_700_000_000,
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

mod arena;
mod engine;
mod incremental;
mod phase_m2;
mod phase_m4;
mod ipc;
mod rules;
mod search;
mod usn;
