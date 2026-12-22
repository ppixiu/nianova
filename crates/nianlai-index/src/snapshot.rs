//! Compact binary snapshot serialization and validation for [`crate::IndexStore`].

use std::collections::BTreeSet;
use std::path::PathBuf;

use nianlai_ext_sdk::{FileCategory, NianlaiError, Result};
use serde::{Deserialize, Serialize};

use crate::exclusion::{
    ExclusionConfig, ExclusionRuleKind, glob_rule_key, normalize_dir_key, normalize_extension,
};

/// Magic bytes identifying a Nianlai compact binary index snapshot.
const SNAPSHOT_MAGIC: &[u8; 8] = b"NLIDX001";
/// Current binary snapshot schema version.
const SNAPSHOT_VERSION: u32 = 3;
/// Fixed header size: 8-byte magic + 4-byte little-endian version.
const HEADER_LEN: usize = SNAPSHOT_MAGIC.len() + std::mem::size_of::<u32>();

/// Hard upper bound enforced before decoding or accepting encoded snapshot bytes (128 MiB).
pub const MAX_SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// Outcome returned by snapshot load operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotLoadStatus {
    /// Snapshot matched configuration and passed all integrity checks.
    Loaded {
        file_count: usize,
        dir_count: usize,
        saved_at_ts: i64,
    },
    /// Snapshot was structurally readable, but its roots or exclusion rules did not match.
    MismatchedConfig,
    /// Snapshot exceeded size bounds, had a bad magic/version, failed decoding, or was corrupt.
    InvalidOrCorrupt,
}

/// Compact serialized directory node referencing [`IndexStoreSnapshot::pool`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DirNodeSnap {
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u8,
}

/// Compact serialized file or folder node referencing [`IndexStoreSnapshot::pool`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileNodeSnap {
    pub id: u64,
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub ext_off: u32,
    pub ext_len: u16,
    pub category: u8,
    pub size_bytes: u64,
    pub modified_ts: i64,
    pub created_ts: u64,
    pub flags: u8,
}

/// Compacted, tombstone-free snapshot of an [`crate::IndexStore`] (excluding launcher apps).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct IndexStoreSnapshot {
    pub pool: String,
    pub dirs: Vec<DirNodeSnap>,
    pub files: Vec<FileNodeSnap>,
    pub explicit_root_keys: Vec<String>,
    pub next_id: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SnapshotPayload {
    pub version: u32,
    pub saved_at_ts: i64,
    pub roots: Vec<String>,
    pub volume_keys: Vec<String>,
    pub exclusion_hash: u64,
    pub store: IndexStoreSnapshot,
}

/// Encode directly into the final buffer, stopping at the cap instead of
/// allocating an unbounded payload followed by another full-size copy.
struct SnapshotBuffer<const LIMIT: usize>(Vec<u8>);

impl<const LIMIT: usize> postcard::ser_flavors::Flavor for SnapshotBuffer<LIMIT> {
    type Output = Vec<u8>;

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        if self.0.len() >= LIMIT {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.0.push(byte);
        Ok(())
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        if bytes.len() > LIMIT.saturating_sub(self.0.len()) {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<Self::Output> {
        Ok(self.0)
    }
}

/// Encodes a validated snapshot payload with magic header and version tag.
pub(crate) fn encode_snapshot(
    saved_at_ts: i64,
    roots: &[PathBuf],
    exclusion_hash: u64,
    store: IndexStoreSnapshot,
    volume_keys: Vec<String>,
) -> Result<Option<Vec<u8>>> {
    let norm_roots = normalize_root_set(roots);
    if norm_roots.is_empty() {
        return Err(NianlaiError::InvalidInput(
            "cannot encode snapshot with empty roots".into(),
        ));
    }
    let payload = SnapshotPayload {
        version: SNAPSHOT_VERSION,
        saved_at_ts,
        roots: norm_roots,
        volume_keys,
        exclusion_hash,
        store,
    };
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(SNAPSHOT_MAGIC);
    out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    match postcard::serialize_with_flavor(&payload, SnapshotBuffer::<MAX_SNAPSHOT_BYTES>(out)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(postcard::Error::SerializeBufferFull) => {
            tracing::warn!(max_bytes = MAX_SNAPSHOT_BYTES, "index too large to cache");
            Ok(None)
        }
        Err(err) => Err(NianlaiError::InvalidInput(format!(
            "failed to encode index snapshot: {err}"
        ))),
    }
}

/// Decodes and checks header, size cap, root set, and exclusion hash.
pub(crate) fn decode_snapshot(
    bytes: &[u8],
    expected_roots: &[PathBuf],
    expected_config: &ExclusionConfig,
    volume_keys: &[String],
) -> DecodeOutcome {
    if bytes.len() < HEADER_LEN || bytes.len() > MAX_SNAPSHOT_BYTES {
        return DecodeOutcome::InvalidOrCorrupt;
    }
    if &bytes[..SNAPSHOT_MAGIC.len()] != SNAPSHOT_MAGIC {
        return DecodeOutcome::InvalidOrCorrupt;
    }
    let header_ver = u32::from_le_bytes([
        bytes[SNAPSHOT_MAGIC.len()],
        bytes[SNAPSHOT_MAGIC.len() + 1],
        bytes[SNAPSHOT_MAGIC.len() + 2],
        bytes[SNAPSHOT_MAGIC.len() + 3],
    ]);
    if header_ver != SNAPSHOT_VERSION {
        return DecodeOutcome::InvalidOrCorrupt;
    }

    let Ok((payload, remainder)) =
        postcard::take_from_bytes::<SnapshotPayload>(&bytes[HEADER_LEN..])
    else {
        return DecodeOutcome::InvalidOrCorrupt;
    };
    if !remainder.is_empty() || payload.version != SNAPSHOT_VERSION {
        return DecodeOutcome::InvalidOrCorrupt;
    }

    let payload_roots = &payload.roots;
    if payload_roots.is_empty() {
        return DecodeOutcome::InvalidOrCorrupt;
    }
    let expected_root_set = normalize_root_set(expected_roots);
    if *payload_roots != expected_root_set || payload.volume_keys != volume_keys {
        return DecodeOutcome::MismatchedConfig;
    }
    let expected_hash = exclusion_config_hash(expected_config);
    if payload.exclusion_hash != expected_hash {
        return DecodeOutcome::MismatchedConfig;
    }

    DecodeOutcome::Payload(payload)
}

pub(crate) enum DecodeOutcome {
    Payload(SnapshotPayload),
    MismatchedConfig,
    InvalidOrCorrupt,
}

/// Computes a deterministic 64-bit FNV-1a hash over canonicalized [`ExclusionConfig`] fields.
pub fn exclusion_config_hash(config: &ExclusionConfig) -> u64 {
    let mut dirs = BTreeSet::new();
    let mut globs = BTreeSet::new();
    let mut exts = BTreeSet::new();

    for rule in &config.rules {
        if !rule.enabled {
            continue;
        }
        let trimmed = rule.pattern.trim();
        if trimmed.is_empty() {
            continue;
        }
        match rule.kind {
            ExclusionRuleKind::Directory => {
                let norm = normalize_dir_key(trimmed);
                if !norm.is_empty() {
                    dirs.insert(norm);
                }
            }
            ExclusionRuleKind::GlobPattern => {
                globs.insert(glob_rule_key(rule));
            }
            ExclusionRuleKind::Extension => {
                let ext = normalize_extension(trimmed);
                if !ext.is_empty() {
                    exts.insert(ext);
                }
            }
        }
    }

    let mut hasher = Fnv1a64::new();
    hasher.update(b"NLIDX-EXCL-V2");
    hash_str_set(&mut hasher, b'D', &dirs);
    hash_str_set(&mut hasher, b'G', &globs);
    hash_str_set(&mut hasher, b'E', &exts);
    hasher.update(&[b'H', u8::from(config.exclude_hidden)]);
    hasher.update(&[b'S', u8::from(config.exclude_system)]);
    match config.max_file_size_bytes {
        None => hasher.update(&[b'M', 0]),
        Some(limit) => {
            hasher.update(&[b'M', 1]);
            hasher.update(&limit.to_le_bytes());
        }
    }
    hasher.finish()
}

pub(crate) fn category_to_u8(category: FileCategory) -> u8 {
    match category {
        FileCategory::All => 0,
        FileCategory::App => 1,
        FileCategory::Document => 2,
        FileCategory::Image => 3,
        FileCategory::Video => 4,
        FileCategory::Audio => 5,
        FileCategory::Code => 6,
        FileCategory::Archive => 7,
        FileCategory::Folder => 8,
        FileCategory::Other => 9,
    }
}

pub(crate) fn category_from_u8(tag: u8) -> Option<FileCategory> {
    match tag {
        0 => Some(FileCategory::All),
        1 => Some(FileCategory::App),
        2 => Some(FileCategory::Document),
        3 => Some(FileCategory::Image),
        4 => Some(FileCategory::Video),
        5 => Some(FileCategory::Audio),
        6 => Some(FileCategory::Code),
        7 => Some(FileCategory::Archive),
        8 => Some(FileCategory::Folder),
        9 => Some(FileCategory::Other),
        _ => None,
    }
}

pub(crate) fn normalize_root_set(roots: &[PathBuf]) -> Vec<String> {
    let mut keys: Vec<_> = crate::engine::dedup_roots(roots.to_vec())
        .iter()
        .map(|path| crate::engine::normalize_root_key(path))
        .collect();
    keys.sort_unstable();
    keys
}

fn hash_str_set(hasher: &mut Fnv1a64, tag: u8, values: &BTreeSet<String>) {
    hasher.update(&[tag]);
    hasher.update(&(values.len() as u64).to_le_bytes());
    for value in values {
        hasher.update(&(value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
    }
}

struct Fnv1a64(u64);

impl Fnv1a64 {
    fn new() -> Self {
        Self(FNV_OFFSET_BASIS)
    }

    fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use nianlai_ext_sdk::FileEntry;
    use tempfile::TempDir;

    use super::*;
    use crate::arena::{IndexMode, IndexStore, NO_PARENT};
    use crate::engine::FallbackIndexEngine;
    use crate::exclusion::ExclusionRule;

    fn rule(id: &str, kind: ExclusionRuleKind, pattern: &str, enabled: bool) -> ExclusionRule {
        ExclusionRule {
            id: id.into(),
            kind,
            pattern: pattern.into(),
            enabled,
            source_pack: None,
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

    fn wait_scan_idle(engine: &FallbackIndexEngine) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !engine.stats().is_scanning {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for index scan to finish");
    }

    fn encode_raw_payload(payload: &SnapshotPayload) -> Vec<u8> {
        let body = postcard::to_allocvec(payload).unwrap();
        let mut out = Vec::with_capacity(HEADER_LEN + body.len());
        out.extend_from_slice(SNAPSHOT_MAGIC);
        out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn snapshot_round_trip_compacts_dead_entries_and_preserves_apps() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let nested = root.join("项目资料").join("子目录");
        let doomed_dir = root.join("to_delete");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&doomed_dir).unwrap();
        fs::write(nested.join("季度报告.docx"), b"report").unwrap();
        fs::write(nested.join("notes.md"), b"notes").unwrap();
        fs::write(doomed_dir.join("dead_file.txt"), b"bye").unwrap();
        fs::write(root.join("dead_root_file.txt"), b"gone").unwrap();

        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let engine = FallbackIndexEngine::new(cfg.clone()).unwrap();
        engine.set_apps(vec![make_app(r"D:\Apps\OldApp.exe", "OldApp.exe")]);
        assert!(!engine.is_snapshot_dirty());

        engine.start_full_scan(vec![root.to_path_buf()]);
        wait_scan_idle(&engine);
        assert!(engine.is_snapshot_dirty());

        // Remove entries directly on the store via exclusion rules? Even better, test tombstone
        // compaction directly on IndexStore AND via FallbackIndexEngine export/load!
        let mut store = IndexStore::new();
        let r = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        let kept_dir = store.insert_dir(r, "项目", false, false);
        let dead_dir = store.insert_dir(r, "废弃目录", false, false);
        store.insert_file(
            kept_dir,
            "季度报告.docx",
            "docx",
            FileCategory::Document,
            100,
            1_700_000_010,
            false,
            false,
        );
        store.insert_file(
            dead_dir,
            "已删除文件_非常长的文件名用来验证字符串池压缩.txt",
            "txt",
            FileCategory::Document,
            200,
            1_700_000_011,
            false,
            false,
        );
        store.insert_file(
            kept_dir,
            "alpha.rs",
            "rs",
            FileCategory::Code,
            300,
            1_700_000_012,
            false,
            false,
        );
        store.remove_path(std::path::Path::new(r"D:\Work\废弃目录"));
        let compact = store.export_snapshot().unwrap();
        assert_eq!(compact.dirs.len(), 2);
        assert_eq!(compact.files.len(), 2);
        assert!(!compact.pool.contains("废弃目录"));
        assert!(!compact.pool.contains("已删除文件"));
        let mut restored = IndexStore::new();
        restored.replace_apps(vec![make_app(r"D:\Apps\FreshApp.exe", "FreshApp.exe")]);
        let (files_n, dirs_n) = restored.load_snapshot(compact).unwrap();
        assert_eq!((files_n, dirs_n), (2, 2));
        assert_eq!(restored.apps().len(), 1);
        assert_eq!(restored.apps()[0].name, "FreshApp.exe");

        // Now test FallbackIndexEngine end-to-end export/load with CJK pinyin & app preservation.
        let mut tightened = cfg.clone();
        tightened
            .rules
            .push(rule("drop_dead", ExclusionRuleKind::Extension, "txt", true));
        let diff = engine.apply_exclusion_config(tightened.clone()).unwrap();
        assert_eq!(diff.newly_excluded_count, 2);

        let bytes = engine
            .export_snapshot_bytes()
            .unwrap()
            .expect("snapshot bytes");
        assert!(
            engine.is_snapshot_dirty(),
            "export is not a successful write"
        );
        engine
            .persist_snapshot(|snapshot| {
                assert_eq!(snapshot.unwrap(), bytes);
                Ok(())
            })
            .unwrap();
        assert!(!engine.is_snapshot_dirty());
        println!(
            "snapshot round-trip test exported {} bytes for {} files / {} dirs",
            bytes.len(),
            engine.stats().file_count,
            engine.stats().dir_count
        );

        let fresh = FallbackIndexEngine::new(tightened).unwrap();
        fresh.set_apps(vec![make_app(r"D:\Apps\NewApp.exe", "NewApp.exe")]);
        let status = fresh
            .load_snapshot_bytes(&bytes, &[root.to_path_buf()])
            .unwrap();
        match status {
            SnapshotLoadStatus::Loaded {
                file_count,
                dir_count,
                saved_at_ts,
            } => {
                assert_eq!(file_count, engine.stats().file_count);
                assert_eq!(dir_count, engine.stats().dir_count);
                assert!(saved_at_ts > 0);
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        assert!(!fresh.is_snapshot_dirty());

        let mru = HashMap::new();
        let g1 = fresh.next_query_gen();
        let (pinyin_hits, _) = fresh
            .search("jdbg", FileCategory::All, 20, &mru, g1)
            .unwrap();
        assert!(pinyin_hits.iter().any(|h| h.title == "季度报告.docx"));

        let g2 = fresh.next_query_gen();
        let (dead_hits, _) = fresh
            .search("dead_file", FileCategory::All, 20, &mru, g2)
            .unwrap();
        assert!(dead_hits.is_empty());

        let g3 = fresh.next_query_gen();
        let (app_hits, _) = fresh
            .search("NewApp", FileCategory::App, 10, &mru, g3)
            .unwrap();
        assert_eq!(app_hits.len(), 1);
        assert_eq!(app_hits[0].title, "NewApp.exe");

        let g4 = fresh.next_query_gen();
        let (old_app_hits, _) = fresh
            .search("OldApp", FileCategory::App, 10, &mru, g4)
            .unwrap();
        assert!(old_app_hits.is_empty());

        engine.stop();
        fresh.stop();
    }

    #[test]
    fn snapshot_rejects_mismatched_roots_exclusion_hash_and_corruption() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("report.md"), b"ok").unwrap();

        let base_cfg = ExclusionConfig {
            rules: vec![
                rule("d1", ExclusionRuleKind::Directory, r"D:\Skip", true),
                rule(
                    "g1",
                    ExclusionRuleKind::GlobPattern,
                    "nl-snapshot-fixture-skip-*",
                    true,
                ),
                rule("e1", ExclusionRuleKind::Extension, "tmp", true),
            ],
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: Some(10_000),
        };
        let engine = FallbackIndexEngine::new(base_cfg.clone()).unwrap();
        engine.start_full_scan(vec![root.to_path_buf()]);
        wait_scan_idle(&engine);
        let bytes = engine.export_snapshot_bytes().unwrap().unwrap();
        engine.stop();

        // Wrong magic.
        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xFF;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&bad_magic, &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Wrong header version.
        let mut bad_ver = bytes.clone();
        bad_ver[SNAPSHOT_MAGIC.len()..HEADER_LEN].copy_from_slice(&99u32.to_le_bytes());
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&bad_ver, &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Truncated bytes and trailing garbage bytes.
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&bytes[..bytes.len() / 2], &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );
        let mut with_trailing = bytes.clone();
        with_trailing.push(0x42);
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&with_trailing, &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Oversized buffer rejected before decoding.
        assert_eq!(
            decode_snapshot(
                &vec![0u8; MAX_SNAPSHOT_BYTES + 1],
                &[root.to_path_buf()],
                &base_cfg,
                &[],
            )
            .status_for_test(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Mismatched roots.
        let other_root = TempDir::new().unwrap();
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&bytes, &[other_root.path().to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::MismatchedConfig
        );

        // Changed exclusion rule across every canonical field.
        let mut cfg_hidden = base_cfg.clone();
        cfg_hidden.exclude_hidden = true;
        let mut cfg_system = base_cfg.clone();
        cfg_system.exclude_system = false;
        let mut cfg_size = base_cfg.clone();
        cfg_size.max_file_size_bytes = Some(20_000);
        let mut cfg_dir = base_cfg.clone();
        cfg_dir.rules[0].pattern = r"D:\OtherSkip".into();
        let mut cfg_glob = base_cfg.clone();
        cfg_glob.rules[1].pattern = "dist".into();
        let mut cfg_ext = base_cfg.clone();
        cfg_ext.rules[2].pattern = "bak".into();
        for variant in [cfg_hidden, cfg_system, cfg_size, cfg_dir, cfg_glob, cfg_ext] {
            assert_eq!(
                FallbackIndexEngine::new(variant)
                    .unwrap()
                    .load_snapshot_bytes(&bytes, &[root.to_path_buf()])
                    .unwrap(),
                SnapshotLoadStatus::MismatchedConfig
            );
        }

        // Disabled rule / rule order / extension dot & casing do NOT change the hash.
        let mut equivalent = ExclusionConfig {
            rules: vec![
                rule("disabled", ExclusionRuleKind::Extension, "xyz", false),
                rule("e1_alt", ExclusionRuleKind::Extension, ".TMP", true),
                rule(
                    "g1_alt",
                    ExclusionRuleKind::GlobPattern,
                    "NL-SNAPSHOT-FIXTURE-SKIP-*",
                    true,
                ),
                rule("d1_alt", ExclusionRuleKind::Directory, r"d:/skip/", true),
            ],
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: Some(10_000),
        };
        assert_eq!(
            exclusion_config_hash(&base_cfg),
            exclusion_config_hash(&equivalent)
        );
        equivalent.max_file_size_bytes = None;
        assert_ne!(
            exclusion_config_hash(&base_cfg),
            exclusion_config_hash(&equivalent)
        );

        let base_payload = SnapshotPayload {
            version: SNAPSHOT_VERSION,
            saved_at_ts: 1_700_000_000,
            roots: vec![normalize_dir_key(&root.to_string_lossy())],
            volume_keys: Vec::new(),
            exclusion_hash: exclusion_config_hash(&base_cfg),
            store: IndexStoreSnapshot {
                pool: "你好.txt".into(),
                dirs: vec![DirNodeSnap {
                    parent: NO_PARENT,
                    name_off: 0,
                    name_len: 6,
                    flags: 0,
                }],
                files: vec![FileNodeSnap {
                    id: 1,
                    parent: 0,
                    name_off: 0,
                    name_len: 10,
                    ext_off: 7,
                    ext_len: 3,
                    category: category_to_u8(FileCategory::Document),
                    size_bytes: 1,
                    modified_ts: 1,
                    created_ts: 0,
                    flags: 0,
                }],
                explicit_root_keys: Vec::new(),
                next_id: 2,
            },
        };

        // Out-of-bounds pool offset.
        let mut oob = base_payload.clone();
        oob.store.files[0].name_len = 50;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&oob), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Invalid UTF-8 char boundary (inside 3-byte '你').
        let mut bad_utf8 = base_payload.clone();
        bad_utf8.store.files[0].name_off = 1;
        bad_utf8.store.files[0].name_len = 2;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&bad_utf8), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Cyclic directory parent pointers.
        let mut cyclic = base_payload.clone();
        cyclic.store.dirs = vec![
            DirNodeSnap {
                parent: 1,
                name_off: 0,
                name_len: 3,
                flags: 0,
            },
            DirNodeSnap {
                parent: 0,
                name_off: 3,
                name_len: 3,
                flags: 0,
            },
        ];
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&cyclic), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Out-of-bounds parent pointer and invalid category tag.
        let mut bad_parent = base_payload.clone();
        bad_parent.store.files[0].parent = 5;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&bad_parent), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        let mut bad_cat = base_payload;
        bad_cat.store.files[0].category = 99;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg)
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&bad_cat), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );
    }

    #[test]
    fn snapshot_survives_paused_startup_and_background_refresh_keeps_results() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("cached_doc.md"), b"cached").unwrap();

        let cfg = ExclusionConfig {
            rules: Vec::new(),
            exclude_hidden: false,
            exclude_system: false,
            max_file_size_bytes: None,
        };
        let seed = FallbackIndexEngine::new(cfg.clone()).unwrap();
        seed.start_full_scan(vec![root.to_path_buf()]);
        wait_scan_idle(&seed);
        let bytes = seed.export_snapshot_bytes().unwrap().unwrap();
        seed.stop();

        let engine = Arc::new(FallbackIndexEngine::new(cfg).unwrap());
        let snap_hits = Arc::new(AtomicUsize::new(0));
        let snap_hits_cb = Arc::clone(&snap_hits);
        let engine_cb = Arc::downgrade(&engine);
        engine.set_snapshot_callback(Arc::new(move || {
            // Confirm no store lock is held when snapshot_callback runs.
            let _ = engine_cb.upgrade().unwrap().stats();
            snap_hits_cb.fetch_add(1, Ordering::AcqRel);
        }));

        let status = engine
            .load_snapshot_bytes(&bytes, &[root.to_path_buf()])
            .unwrap();
        assert!(matches!(status, SnapshotLoadStatus::Loaded { .. }));
        assert!(!engine.is_snapshot_dirty());
        assert_eq!(snap_hits.load(Ordering::Acquire), 0);

        engine.set_paused(true);
        engine.start_full_scan(vec![root.to_path_buf()]);
        assert_eq!(engine.stats().mode, IndexMode::Paused);
        assert!(engine.stats().file_count > 0);

        let mru = HashMap::new();
        let g1 = engine.next_query_gen();
        let (paused_hits, _) = engine
            .search("cached_doc", FileCategory::All, 10, &mru, g1)
            .unwrap();
        assert_eq!(paused_hits.len(), 1);
        assert_eq!(snap_hits.load(Ordering::Acquire), 0);

        fs::write(root.join("fresh_doc.md"), b"fresh").unwrap();
        engine.set_paused(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if snap_hits.load(Ordering::Acquire) >= 1 && !engine.stats().is_scanning {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(snap_hits.load(Ordering::Acquire) >= 1);
        assert!(engine.is_snapshot_dirty());

        let g2 = engine.next_query_gen();
        let (fresh_hits, _) = engine
            .search("fresh_doc", FileCategory::All, 10, &mru, g2)
            .unwrap();
        assert_eq!(fresh_hits.len(), 1);

        let refreshed = engine.export_snapshot_bytes().unwrap().unwrap();
        assert!(!refreshed.is_empty());
        assert!(engine.is_snapshot_dirty());
        engine.persist_snapshot(|_| Ok(())).unwrap();
        assert!(!engine.is_snapshot_dirty());
        engine.stop();
    }

    #[test]
    fn volume_snapshot_identity_mismatch() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("file.txt"), b"file").unwrap();
        let roots = vec![tmp.path().to_owned()];
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        engine.set_snapshot_volume_keys(vec!["first".into()]);
        engine.start_full_scan(roots.clone());
        engine.wait_for_scan_test();
        let bytes = engine.export_snapshot_bytes().unwrap().unwrap();
        let other = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        other.set_snapshot_volume_keys(vec!["replacement".into()]);
        assert_eq!(
            other.load_snapshot_bytes(&bytes, &roots).unwrap(),
            SnapshotLoadStatus::MismatchedConfig
        );
        assert_eq!(other.stats().file_count, 0);
    }

    #[test]
    fn paused_root_change_invalidates_results_and_old_snapshot() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("a");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("old.txt"), b"old").unwrap();
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        engine.start_full_scan(vec![nested.clone(), root.clone(), root.clone()]);
        wait_scan_idle(&engine);
        let bytes = engine.export_snapshot_bytes().unwrap().unwrap();
        engine.set_paused(true);
        let same = vec![nested, root.clone(), root.join(".")];
        assert!(matches!(
            engine.load_snapshot_bytes(&bytes, &same).unwrap(),
            SnapshotLoadStatus::Loaded { .. }
        ));
        engine.start_full_scan(same);
        assert_eq!(engine.stats().file_count, 1);
        engine.start_full_scan(vec![tmp.path().join("b")]);
        assert_eq!(engine.stats().file_count, 0);
        assert!(engine.export_snapshot_bytes().unwrap().is_none());
        engine.start_full_scan(vec![]);
        engine.set_paused(false);
        engine
            .persist_snapshot(|bytes| {
                assert!(bytes.is_none());
                Ok(())
            })
            .unwrap();
        assert!(!engine.is_snapshot_dirty());
        assert!(!engine.stats().is_scanning);
    }

    #[test]
    fn durable_ack_preserves_newer_changes_and_write_failure_is_retryable() {
        let tmp = TempDir::new().unwrap();
        let engine = FallbackIndexEngine::new(ExclusionConfig::default()).unwrap();
        engine.start_full_scan(vec![tmp.path().to_owned()]);
        wait_scan_idle(&engine);
        engine.set_paused(true);
        let err =
            engine.persist_snapshot(|_| Err(NianlaiError::Storage("simulated disk full".into())));
        assert!(err.is_err());
        assert!(engine.is_snapshot_dirty());
        engine
            .persist_snapshot(|bytes| {
                assert!(bytes.is_some());
                engine.start_full_scan(Vec::new());
                Ok(())
            })
            .unwrap();
        assert!(engine.is_snapshot_dirty());
        engine
            .persist_snapshot(|bytes| {
                assert!(bytes.is_none());
                Ok(())
            })
            .unwrap();
        assert!(!engine.is_snapshot_dirty());
    }

    #[test]
    fn relaxed_rule_cannot_label_partial_snapshot_while_paused() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("file.txt"), b"abc").unwrap();
        let config = ExclusionConfig {
            max_file_size_bytes: Some(1),
            ..ExclusionConfig::default()
        };
        let engine = FallbackIndexEngine::new(config).unwrap();
        engine.start_full_scan(vec![tmp.path().to_owned()]);
        wait_scan_idle(&engine);
        engine.set_paused(true);
        engine
            .apply_exclusion_config(ExclusionConfig::default())
            .unwrap();
        assert!(engine.export_snapshot_bytes().unwrap().is_none());
        engine.set_paused(false);
        wait_scan_idle(&engine);
        assert_eq!(engine.stats().file_count, 1);
        assert!(engine.export_snapshot_bytes().unwrap().is_some());
    }

    #[test]
    fn snapshot_writer_stops_before_exceeding_limit() {
        use postcard::ser_flavors::Flavor;
        let mut buffer = SnapshotBuffer::<4>(Vec::new());
        buffer.try_extend(b"abc").unwrap();
        assert_eq!(
            buffer.try_extend(b"de"),
            Err(postcard::Error::SerializeBufferFull)
        );
        buffer.try_push(b'd').unwrap();
        assert_eq!(
            buffer.try_push(b'e'),
            Err(postcard::Error::SerializeBufferFull)
        );
        assert_eq!(buffer.finalize().unwrap(), b"abcd");
    }

    impl DecodeOutcome {
        fn status_for_test(self) -> SnapshotLoadStatus {
            match self {
                Self::Payload(_) => SnapshotLoadStatus::Loaded {
                    file_count: 0,
                    dir_count: 0,
                    saved_at_ts: 0,
                },
                Self::MismatchedConfig => SnapshotLoadStatus::MismatchedConfig,
                Self::InvalidOrCorrupt => SnapshotLoadStatus::InvalidOrCorrupt,
            }
        }
    }
}
