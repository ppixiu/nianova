//! Compact binary snapshot serialization and validation for [`crate::IndexStore`].
//!
//! Schema v4 is a pure little-endian streaming layout with no intermediate serde
//! or arena-snapshot structures:
//! 1. 12-byte header: `NVIDX001` + `version: u32` (= 4).
//! 2. Metadata header: `saved_at_ts: i64`, `exclusion_hash: u64`, `roots`,
//!    `volume_keys`, `explicit_root_keys` (each `u32` count + `u32` byte-len UTF-8
//!    strings, count <= 1024), `next_id: u64`, `has_meta: u8`, `pool_len: u32`,
//!    `dir_count: u32`, `file_count: u32`.
//! 3. UTF-8 string pool (`pool_len` raw bytes).
//! 4. `dir_count` 11-byte dir records (`parent: u32`, `name_off: u32`,
//!    `name_len: u16`, `flags: u8`).
//! 5. `file_count` file records: 12-byte fixed part (`parent: u32`, `name_off: u32`,
//!    `name_len: u16`, `category: u8`, `flags: u8`) plus 24-byte metadata
//!    (`size_bytes: u64`, `modified_ts: i64`, `created_ts: u64`) when `has_meta == 1`.
//! 6. Sparse `created_ts` section only when `has_meta == 0`: `sparse_count: u32`
//!    followed by `sparse_count` 12-byte records (`file_idx: u32`, `created_ts: u64`).

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use nianova_ext_sdk::{FileCategory, NianovaError, Result};

use crate::arena::IndexStore;
use crate::exclusion::{
    ExclusionConfig, ExclusionRuleKind, glob_rule_key, normalize_dir_key, normalize_extension,
};

/// Magic bytes identifying a Nianova compact binary index snapshot.
pub(crate) const SNAPSHOT_MAGIC: &[u8; 8] = b"NVIDX001";
/// Current binary snapshot schema version.
pub(crate) const SNAPSHOT_VERSION: u32 = 4;
/// Fixed header size: 8-byte magic + 4-byte little-endian version.
#[cfg(test)]
const HEADER_LEN: usize = SNAPSHOT_MAGIC.len() + std::mem::size_of::<u32>();

/// Hard upper bound enforced before decoding or accepting encoded snapshot bytes (128 MiB).
pub const MAX_SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;

/// Upper bound on path/root/volume string list entries in the metadata header.
pub(crate) const MAX_HEADER_LIST_ITEMS: u32 = 1024;
pub(crate) const DIR_RECORD_BYTES: u64 = 11;
pub(crate) const FILE_FIXED_BYTES: u64 = 12;
pub(crate) const FILE_META_BYTES: u64 = 24;
pub(crate) const SPARSE_RECORD_BYTES: u64 = 12;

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

#[derive(Debug)]
pub(crate) struct SnapshotLimitExceeded;

impl fmt::Display for SnapshotLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("snapshot size limit exceeded")
    }
}

impl std::error::Error for SnapshotLimitExceeded {}

pub(crate) fn limit_exceeded_io_error() -> io::Error {
    io::Error::other(SnapshotLimitExceeded)
}

pub(crate) fn invalid_data_io_error(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn is_limit_exceeded(err: &io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<SnapshotLimitExceeded>())
}

/// `Write` adapter that aborts with [`SnapshotLimitExceeded`] as soon as more
/// than `LIMIT` bytes would be written to the underlying stream.
pub(crate) struct LimitedWriter<W, const LIMIT: usize> {
    inner: W,
    written: usize,
}

impl<W, const LIMIT: usize> LimitedWriter<W, LIMIT> {
    pub fn new(inner: W) -> Self {
        Self { inner, written: 0 }
    }
}

impl<W: Write, const LIMIT: usize> Write for LimitedWriter<W, LIMIT> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let remaining = LIMIT.saturating_sub(self.written);
        if buf.len() > remaining {
            return Err(limit_exceeded_io_error());
        }
        let n = self.inner.write(buf)?;
        self.written += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// `Read` adapter that never reads more than `LIMIT` bytes from the inner reader.
pub(crate) struct LimitedReader<R, const LIMIT: usize> {
    inner: R,
    remaining: usize,
}

impl<R, const LIMIT: usize> LimitedReader<R, LIMIT> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: LIMIT,
        }
    }

    pub fn remaining(&self) -> usize {
        self.remaining
    }
}

impl<R: Read, const LIMIT: usize> Read for LimitedReader<R, LIMIT> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let cap = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..cap])?;
        self.remaining -= n;
        Ok(n)
    }
}

pub(crate) fn write_string_list<W: Write + ?Sized>(w: &mut W, items: &[String]) -> io::Result<()> {
    if items.len() > MAX_HEADER_LIST_ITEMS as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot string list exceeds item limit",
        ));
    }
    w.write_all(&(items.len() as u32).to_le_bytes())?;
    for item in items {
        let bytes = item.as_bytes();
        if bytes.len() > MAX_SNAPSHOT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot header string too large",
            ));
        }
        w.write_all(&(bytes.len() as u32).to_le_bytes())?;
        w.write_all(bytes)?;
    }
    Ok(())
}

fn read_string_list<R: Read>(
    r: &mut LimitedReader<R, MAX_SNAPSHOT_BYTES>,
) -> io::Result<Vec<String>> {
    let count = u32::from_le_bytes(read_arr::<4, _>(r)?);
    if count > MAX_HEADER_LIST_ITEMS {
        return Err(invalid_data_io_error(
            "snapshot string list count exceeds limit",
        ));
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let len = u32::from_le_bytes(read_arr::<4, _>(r)?) as usize;
        if len > r.remaining() {
            return Err(invalid_data_io_error(
                "snapshot header string length exceeds byte budget",
            ));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)?;
        let s = String::from_utf8(buf)
            .map_err(|_| invalid_data_io_error("snapshot header string is not valid UTF-8"))?;
        out.push(s);
    }
    Ok(out)
}

#[inline]
pub(crate) fn read_arr<const N: usize, R: Read + ?Sized>(r: &mut R) -> io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Streams an `IndexStore` snapshot in schema v4 directly into `writer`.
///
/// Returns `Ok(true)` when the complete snapshot fit within `MAX_SNAPSHOT_BYTES`,
/// and `Ok(false)` when it exceeded the cap (the writer may already contain a
/// prefix; atomic persistence layers discard their temporary target on `false`).
pub(crate) fn write_snapshot_stream<W: Write + ?Sized>(
    writer: &mut W,
    store: &IndexStore,
    saved_at_ts: i64,
    roots: &[PathBuf],
    exclusion_hash: u64,
    volume_keys: &[String],
) -> Result<bool> {
    let norm_roots = normalize_root_set(roots);
    if norm_roots.is_empty() {
        return Err(NianovaError::InvalidInput(
            "cannot encode snapshot with empty roots".into(),
        ));
    }
    let mut limited = LimitedWriter::<_, MAX_SNAPSHOT_BYTES>::new(writer);
    match store.write_v4_stream(
        &mut limited,
        saved_at_ts,
        exclusion_hash,
        &norm_roots,
        volume_keys,
    ) {
        Ok(()) => Ok(true),
        Err(err) if is_limit_exceeded(&err) => {
            tracing::warn!(max_bytes = MAX_SNAPSHOT_BYTES, "index too large to cache");
            Ok(false)
        }
        Err(err) => Err(NianovaError::Io(err)),
    }
}

enum StreamLoadError {
    Mismatch,
    Corrupt,
}

impl From<io::Error> for StreamLoadError {
    fn from(_: io::Error) -> Self {
        Self::Corrupt
    }
}

/// Reads and validates a schema v4 snapshot from `reader` into `store`.
///
/// Metadata header (magic, version, roots, volume keys, exclusion hash) is
/// verified before allocating or reading any arena body data. Corrupt bodies
/// never partially mutate `store`.
pub(crate) fn read_snapshot_stream<R: Read>(
    reader: R,
    store: &mut IndexStore,
    expected_roots: &[PathBuf],
    expected_config: &ExclusionConfig,
    expected_volume_keys: &[String],
) -> SnapshotLoadStatus {
    let mut limited = LimitedReader::<_, MAX_SNAPSHOT_BYTES>::new(reader);
    let result = (|()| -> std::result::Result<(usize, usize, i64), StreamLoadError> {
        let magic = read_arr::<8, _>(&mut limited)?;
        if &magic != SNAPSHOT_MAGIC || read_u32(&mut limited)? != SNAPSHOT_VERSION {
            return Err(StreamLoadError::Corrupt);
        }
        let saved_at_ts = read_i64(&mut limited)?;
        let exclusion_hash = read_u64(&mut limited)?;
        let roots = read_string_list(&mut limited)?;
        let volume_keys = read_string_list(&mut limited)?;
        let explicit_root_keys = read_string_list(&mut limited)?;

        if roots.is_empty() {
            return Err(StreamLoadError::Corrupt);
        }
        if roots != normalize_root_set(expected_roots)
            || volume_keys != expected_volume_keys
            || exclusion_hash != exclusion_config_hash(expected_config)
        {
            return Err(StreamLoadError::Mismatch);
        }

        let next_id = read_u64(&mut limited)?;
        let has_meta = match read_u8(&mut limited)? {
            0 => false,
            1 => true,
            _ => return Err(StreamLoadError::Corrupt),
        };
        let pool_len = read_u32(&mut limited)?;
        let dir_count = read_u32(&mut limited)?;
        let file_count = read_u32(&mut limited)?;

        let file_rec_bytes = if has_meta {
            FILE_FIXED_BYTES + FILE_META_BYTES
        } else {
            FILE_FIXED_BYTES
        };
        let declared_body_bytes = u64::from(pool_len)
            + u64::from(dir_count) * DIR_RECORD_BYTES
            + u64::from(file_count) * file_rec_bytes
            + if has_meta { 0 } else { 4 };
        if declared_body_bytes > MAX_SNAPSHOT_BYTES as u64 {
            return Err(StreamLoadError::Corrupt);
        }

        let (loaded_files, loaded_dirs) = store.read_v4_body(
            &mut limited,
            pool_len,
            dir_count,
            file_count,
            has_meta,
            next_id,
            explicit_root_keys,
        )?;
        Ok((loaded_files, loaded_dirs, saved_at_ts))
    })(());

    match result {
        Ok((file_count, dir_count, saved_at_ts)) => SnapshotLoadStatus::Loaded {
            file_count,
            dir_count,
            saved_at_ts,
        },
        Err(StreamLoadError::Mismatch) => SnapshotLoadStatus::MismatchedConfig,
        Err(StreamLoadError::Corrupt) => SnapshotLoadStatus::InvalidOrCorrupt,
    }
}

fn read_u8(r: &mut LimitedReader<impl Read, MAX_SNAPSHOT_BYTES>) -> io::Result<u8> {
    Ok(read_arr::<1, _>(r)?[0])
}

fn read_u32(r: &mut LimitedReader<impl Read, MAX_SNAPSHOT_BYTES>) -> io::Result<u32> {
    Ok(u32::from_le_bytes(read_arr::<4, _>(r)?))
}

fn read_u64(r: &mut LimitedReader<impl Read, MAX_SNAPSHOT_BYTES>) -> io::Result<u64> {
    Ok(u64::from_le_bytes(read_arr::<8, _>(r)?))
}

fn read_i64(r: &mut LimitedReader<impl Read, MAX_SNAPSHOT_BYTES>) -> io::Result<i64> {
    Ok(i64::from_le_bytes(read_arr::<8, _>(r)?))
}

pub(crate) struct V4HeaderInfo<'a> {
    pub saved_at_ts: i64,
    pub exclusion_hash: u64,
    pub roots: &'a [String],
    pub volume_keys: &'a [String],
    pub explicit_root_keys: &'a [String],
    pub next_id: u64,
    pub has_meta: bool,
    pub pool_len: u32,
    pub dir_count: u32,
    pub file_count: u32,
}

pub(crate) fn write_v4_header<W: Write + ?Sized>(
    w: &mut W,
    info: &V4HeaderInfo<'_>,
) -> io::Result<()> {
    w.write_all(SNAPSHOT_MAGIC)?;
    w.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
    w.write_all(&info.saved_at_ts.to_le_bytes())?;
    w.write_all(&info.exclusion_hash.to_le_bytes())?;
    write_string_list(w, info.roots)?;
    write_string_list(w, info.volume_keys)?;
    write_string_list(w, info.explicit_root_keys)?;
    w.write_all(&info.next_id.to_le_bytes())?;
    w.write_all(&[u8::from(info.has_meta)])?;
    w.write_all(&info.pool_len.to_le_bytes())?;
    w.write_all(&info.dir_count.to_le_bytes())?;
    w.write_all(&info.file_count.to_le_bytes())?;
    Ok(())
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

    use nianova_ext_sdk::FileEntry;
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

    #[derive(Clone)]
    struct RawTestDir {
        parent: u32,
        name_off: u32,
        name_len: u16,
        flags: u8,
    }

    #[derive(Clone)]
    struct RawTestFile {
        parent: u32,
        name_off: u32,
        name_len: u16,
        category: u8,
        size_bytes: u64,
        modified_ts: i64,
        created_ts: u64,
        flags: u8,
    }

    #[derive(Clone)]
    struct RawTestPayload {
        saved_at_ts: i64,
        roots: Vec<String>,
        volume_keys: Vec<String>,
        exclusion_hash: u64,
        next_id: u64,
        pool: String,
        explicit_root_keys: Vec<String>,
        dirs: Vec<RawTestDir>,
        files: Vec<RawTestFile>,
    }

    fn encode_raw_payload(payload: &RawTestPayload) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + 512);
        write_v4_header(
            &mut out,
            &V4HeaderInfo {
                saved_at_ts: payload.saved_at_ts,
                exclusion_hash: payload.exclusion_hash,
                roots: &payload.roots,
                volume_keys: &payload.volume_keys,
                explicit_root_keys: &payload.explicit_root_keys,
                next_id: payload.next_id,
                has_meta: true,
                pool_len: payload.pool.len() as u32,
                dir_count: payload.dirs.len() as u32,
                file_count: payload.files.len() as u32,
            },
        )
        .unwrap();
        out.extend_from_slice(payload.pool.as_bytes());
        for d in &payload.dirs {
            out.extend_from_slice(&d.parent.to_le_bytes());
            out.extend_from_slice(&d.name_off.to_le_bytes());
            out.extend_from_slice(&d.name_len.to_le_bytes());
            out.push(d.flags);
        }
        for f in &payload.files {
            out.extend_from_slice(&f.parent.to_le_bytes());
            out.extend_from_slice(&f.name_off.to_le_bytes());
            out.extend_from_slice(&f.name_len.to_le_bytes());
            out.push(f.category);
            out.push(f.flags);
            out.extend_from_slice(&f.size_bytes.to_le_bytes());
            out.extend_from_slice(&f.modified_ts.to_le_bytes());
            out.extend_from_slice(&f.created_ts.to_le_bytes());
        }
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
        let compact_text = String::from_utf8_lossy(&compact);
        assert!(!compact_text.contains("废弃目录"));
        assert!(!compact_text.contains("已删除文件"));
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
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&vec![0u8; MAX_SNAPSHOT_BYTES + 1], &[root.to_path_buf()])
                .unwrap(),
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

        let base_payload = RawTestPayload {
            saved_at_ts: 1_700_000_000,
            roots: normalize_root_set(&[root.to_path_buf()]),
            volume_keys: Vec::new(),
            exclusion_hash: exclusion_config_hash(&base_cfg),
            next_id: 2,
            pool: "你好.txt".into(),
            explicit_root_keys: Vec::new(),
            dirs: vec![RawTestDir {
                parent: NO_PARENT,
                name_off: 0,
                name_len: 6,
                flags: 0,
            }],
            files: vec![RawTestFile {
                parent: 0,
                name_off: 0,
                name_len: 10,
                category: category_to_u8(FileCategory::Document),
                size_bytes: 1,
                modified_ts: 1,
                created_ts: 0,
                flags: 0,
            }],
        };

        // Out-of-bounds pool offset.
        let mut oob = base_payload.clone();
        oob.files[0].name_len = 50;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&oob), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Invalid UTF-8 char boundary (inside 3-byte '你').
        let mut bad_utf8 = base_payload.clone();
        bad_utf8.files[0].name_off = 1;
        bad_utf8.files[0].name_len = 2;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&bad_utf8), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        // Cyclic directory parent pointers.
        let mut cyclic = base_payload.clone();
        cyclic.dirs = vec![
            RawTestDir {
                parent: 1,
                name_off: 0,
                name_len: 3,
                flags: 0,
            },
            RawTestDir {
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
        bad_parent.files[0].parent = 5;
        assert_eq!(
            FallbackIndexEngine::new(base_cfg.clone())
                .unwrap()
                .load_snapshot_bytes(&encode_raw_payload(&bad_parent), &[root.to_path_buf()])
                .unwrap(),
            SnapshotLoadStatus::InvalidOrCorrupt
        );

        let mut bad_cat = base_payload;
        bad_cat.files[0].category = 99;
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
            engine.persist_snapshot(|_| Err(NianovaError::Storage("simulated disk full".into())));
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
        let mut out = Vec::new();
        {
            let mut buffer = LimitedWriter::<_, 4>::new(&mut out);
            buffer.write_all(b"abc").unwrap();
            assert!(buffer.write_all(b"de").is_err());
            buffer.write_all(b"d").unwrap();
            assert!(buffer.write_all(b"e").is_err());
        }
        assert_eq!(out, b"abcd");
    }
}
