use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use nianova_ext_sdk::{FileCategory, FileEntry};
use nianova_platform::{UsnJournalCursor, UsnRecordEvent, UsnSnapshot, UsnVolumeEntry};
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

fn cfg_default() -> ExclusionConfig {
    ExclusionConfig {
        rules: Vec::new(),
        exclude_hidden: false,
        exclude_system: false,
        max_file_size_bytes: None,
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

fn make_app(path: &str, name: &str) -> FileEntry {
    FileEntry {
        id: 0,
        name: name.into(),
        path: path.into(),
        parent_dir: r"D:\Apps".into(),
        extension: "exe".into(),
        category: FileCategory::App,
        size_bytes: 512,
        modified_ts: 1_700_000_000,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    }
}

/// Inserts non-hidden/non-system files from `(name, ext, category, size_bytes, modified_ts)` rows.
fn insert_files(
    store: &mut IndexStore,
    parent: u32,
    rows: &[(&str, &str, FileCategory, u64, i64)],
) {
    for &(name, ext, cat, size, ts) in rows {
        store.insert_file(parent, name, ext, cat, size, ts, false, false);
    }
}

fn usn_entry(frn: u64, parent_frn: u64, name: &str, is_dir: bool, hidden: bool) -> UsnVolumeEntry {
    UsnVolumeEntry {
        frn,
        parent_frn,
        name: name.into(),
        is_dir,
        is_hidden: hidden,
        is_system: false,
    }
}

fn usn_rename(frn: u64, parent_frn: u64, name: &str, is_dir: bool) -> UsnRecordEvent {
    UsnRecordEvent::Rename {
        frn,
        parent_frn,
        name: name.into(),
        is_dir,
        is_hidden: false,
        is_system: false,
    }
}

fn usn_snapshot(
    volume: &str,
    journal_id: u64,
    next_usn: i64,
    entries: Vec<UsnVolumeEntry>,
) -> UsnSnapshot {
    UsnSnapshot::from_entries(
        volume.into(),
        UsnJournalCursor {
            journal_id,
            next_usn,
        },
        entries,
    )
}

fn search_titles(
    engine: &SearchEngine,
    store: &IndexStore,
    query: &str,
    category: FileCategory,
    limit: usize,
) -> Vec<String> {
    engine
        .search(
            store,
            query,
            category,
            limit,
            &HashMap::new(),
            &AtomicU64::new(1),
            1,
        )
        .unwrap()
        .0
        .into_iter()
        .map(|hit| hit.title)
        .collect()
}

mod arena;
mod engine;
mod incremental;
mod ipc;
mod launcher;
mod phase_b;
mod phase_m2;
mod phase_m4;
mod rules;
mod search;
mod usn;
