//! Compact read-only mmap v5 fallback index, streaming builder, and delta overlay.
//!
//! Layout v5 (`NVIDX002`, version = 5) is an immutable generation file with no 128 MiB
//! hard limit. All sections start on 8-byte-aligned offsets and are validated strictly
//! before a [`MappedIndexStore`] can serve queries. In-memory residency stays near zero:
//! the string pool and node arrays live in the OS page cache via `ReadOnlyFileMapping`,
//! and only a tiny sparse 14-day activity table (`recent`) plus a small [`DeltaOverlay`]
//! are kept on the heap.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nianova_ext_sdk::{FileCategory, FileEntry};
use nianova_platform::ReadOnlyFileMapping;
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;

use crate::arena::{
    DirNode, FileNode, IndexStore, NO_PARENT, append_segment, build_flags, pack_flags_cat,
    write_normalized_key_into,
};
use crate::engine::{SEARCH_RAYON_POOL, ScannedDir, is_same_or_descendant};
use crate::exclusion::normalize_dir_key;
use crate::search::{SearchSource, name_letters};

/// 8-byte magic for mapped v5 files.
pub const MAPPED_MAGIC: &[u8; 8] = b"NVIDX002";
/// Binary schema version of [`MappedIndexStore`].
pub const MAPPED_VERSION: u32 = 5;
/// Fixed v5 header length in bytes (multiple of 8).
pub const V5_HEADER_LEN: usize = 120;
/// Size of an on-disk directory record (`MappedDirNode`).
pub const MAPPED_DIR_NODE_BYTES: usize = 12;
/// Size of an on-disk file record (`MappedFileNode`, matches `FileNode` bit layout).
pub const MAPPED_FILE_NODE_BYTES: usize = 16;
/// Size of an on-disk sparse recent activity record (`file_idx: u32, pad: u32, ts: i64`).
pub const MAPPED_RECENT_BYTES: usize = 16;
/// Recent activity window (14 days, in seconds) stored in `recent`.
pub const MAPPED_RECENT_WINDOW_SECS: i64 = 14 * 86_400;
/// Maximum accumulated delta mutations before `DeltaOverlay::needs_compaction` is set.
pub const DELTA_COMPACTION_THRESHOLD: usize = 10_000;

const FLAG_ALIVE_U16: u16 = 1 << 8;

// Header field offsets (all integers little-endian).
const H_MAGIC: usize = 0;
const H_VERSION: usize = 8;
const H_FLAGS: usize = 12;
const H_SAVED_AT: usize = 16;
const H_EXCL_HASH: usize = 24;
const H_META_OFF: usize = 32;
const H_META_LEN: usize = 40;
const H_POOL_OFF: usize = 48;
const H_POOL_LEN: usize = 56;
const H_DIRS_OFF: usize = 64;
const H_DIRS_COUNT: usize = 72;
const H_FILES_OFF: usize = 80;
const H_FILES_COUNT: usize = 88;
const H_RECENT_OFF: usize = 96;
const H_RECENT_COUNT: usize = 104;
const H_CONTENT_HASH: usize = 112;

/// On-disk 12-byte directory node (`parent`, `name_off`, `name_len`, `flags`, `_pad`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedDirNode {
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u8,
    pub _pad: u8,
}

/// On-disk 16-byte file node with the exact `FileNode` bit layout.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedFileNode {
    pub search_letters: u32,
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags_cat: u16,
}

const _: () = assert!(std::mem::size_of::<MappedDirNode>() == MAPPED_DIR_NODE_BYTES);
const _: () = assert!(std::mem::size_of::<MappedFileNode>() == MAPPED_FILE_NODE_BYTES);
const _: () = assert!(V5_HEADER_LEN.is_multiple_of(8));

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn align8(value: usize) -> io::Result<usize> {
    value
        .checked_add(7)
        .map(|v| v & !7)
        .ok_or_else(|| invalid_data("v5 offset overflow"))
}

fn read_u16(b: &[u8], off: usize) -> io::Result<u16> {
    let s = b
        .get(off..off + 2)
        .ok_or_else(|| invalid_data("truncated u16 field"))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(b: &[u8], off: usize) -> io::Result<u32> {
    let s = b
        .get(off..off + 4)
        .ok_or_else(|| invalid_data("truncated u32 field"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(b: &[u8], off: usize) -> io::Result<u64> {
    let s = b
        .get(off..off + 8)
        .ok_or_else(|| invalid_data("truncated u64 field"))?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(s);
    Ok(u64::from_le_bytes(arr))
}

fn read_i64(b: &[u8], off: usize) -> io::Result<i64> {
    Ok(read_u64(b, off)? as i64)
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_i64_le(buf: &mut [u8], off: usize, v: i64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn write_u16_le(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

/// FNV-1a 64-bit over the concatenated logical segment contents.
fn compute_content_hash(meta: &[u8], pool: &[u8], dirs: &[u8], files: &[u8], recent: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for seg in [meta, pool, dirs, files, recent] {
        for &byte in seg {
            h ^= u64::from(byte);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

fn fnv_update(h: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *h ^= u64::from(byte);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct V5Layout {
    pub saved_at_ts: i64,
    pub exclusion_hash: u64,
    pub meta_off: usize,
    pub meta_len: usize,
    pub pool_off: usize,
    pub pool_len: usize,
    pub dirs_off: usize,
    pub dirs_count: usize,
    pub files_off: usize,
    pub files_count: usize,
    pub recent_off: usize,
    pub recent_count: usize,
    pub content_hash: u64,
}

impl V5Layout {
    fn pool_range(&self) -> std::ops::Range<usize> {
        self.pool_off..self.pool_off + self.pool_len
    }
}

struct V5Meta {
    roots: Vec<PathBuf>,
    volume_keys: Vec<String>,
    explicit_root_keys: Vec<String>,
    regular_file_count: usize,
}

fn encode_meta(
    roots: &[PathBuf],
    volume_keys: &[String],
    explicit_root_keys: &[String],
    regular_file_count: u64,
) -> Vec<u8> {
    fn write_list(out: &mut Vec<u8>, items: Vec<String>) {
        let mut items = items;
        items.sort_unstable();
        items.dedup();
        push_u32(out, u32::try_from(items.len()).unwrap_or(u32::MAX));
        for item in items {
            let bytes = item.as_bytes();
            let len = u32::try_from(bytes.len()).unwrap_or(0);
            push_u32(out, len);
            out.extend_from_slice(&bytes[..len as usize]);
        }
    }
    let mut out = Vec::with_capacity(256);
    push_u64(&mut out, regular_file_count);
    write_list(
        &mut out,
        roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    );
    write_list(&mut out, volume_keys.to_vec());
    write_list(&mut out, explicit_root_keys.to_vec());
    out
}

struct MetaReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> MetaReader<'a> {
    fn read_u32(&mut self) -> io::Result<u32> {
        let v = read_u32(self.buf, self.pos)?;
        self.pos += 4;
        Ok(v)
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        let v = read_u64(self.buf, self.pos)?;
        self.pos += 8;
        Ok(v)
    }

    fn read_string(&mut self) -> io::Result<String> {
        let len = self.read_u32()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| invalid_data("meta string length overflow"))?;
        let s = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| invalid_data("meta string out of bounds"))?;
        self.pos = end;
        std::str::from_utf8(s)
            .map(str::to_owned)
            .map_err(|_| invalid_data("meta string is not valid UTF-8"))
    }

    fn read_list(&mut self, max_items: usize) -> io::Result<Vec<String>> {
        let count = self.read_u32()? as usize;
        if count > max_items {
            return Err(invalid_data("meta list count exceeds limit"));
        }
        let mut out = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            out.push(self.read_string()?);
        }
        Ok(out)
    }
}

fn decode_meta(raw: &[u8]) -> io::Result<V5Meta> {
    let mut r = MetaReader { buf: raw, pos: 0 };
    let regular_file_count =
        usize::try_from(r.read_u64()?).map_err(|_| invalid_data("regular_file_count overflow"))?;
    // Each list entry consumes at least 4 bytes of length prefix.
    let remaining_limit = raw.len().saturating_sub(r.pos) / 4;
    let roots_raw = r.read_list(remaining_limit)?;
    let remaining_limit = raw.len().saturating_sub(r.pos) / 4;
    let volume_keys = r.read_list(remaining_limit)?;
    let remaining_limit = raw.len().saturating_sub(r.pos) / 4;
    let explicit_root_keys = r.read_list(remaining_limit)?;
    if r.pos != raw.len() {
        return Err(invalid_data("meta blob has trailing bytes"));
    }
    Ok(V5Meta {
        roots: roots_raw.into_iter().map(PathBuf::from).collect(),
        volume_keys,
        explicit_root_keys,
        regular_file_count,
    })
}

/// Strictly parses header, checks layout/alignment/bounds/checksum, then validates every
/// dir/file node reference and UTF-8 span plus the sparse `recent` table. Never UB on failure.
fn parse_and_validate(bytes: &[u8]) -> io::Result<(V5Layout, V5Meta)> {
    if bytes.len() < V5_HEADER_LEN {
        return Err(invalid_data("file smaller than v5 header"));
    }
    if &bytes[H_MAGIC..H_MAGIC + 8] != MAPPED_MAGIC {
        return Err(invalid_data("bad v5 magic"));
    }
    if read_u32(bytes, H_VERSION)? != MAPPED_VERSION {
        return Err(invalid_data("unsupported v5 version"));
    }
    let to_usize = |v: u64, label: &str| -> io::Result<usize> {
        usize::try_from(v).map_err(|_| invalid_data(format!("{label} does not fit in usize")))
    };
    let layout = V5Layout {
        saved_at_ts: read_i64(bytes, H_SAVED_AT)?,
        exclusion_hash: read_u64(bytes, H_EXCL_HASH)?,
        meta_off: to_usize(read_u64(bytes, H_META_OFF)?, "meta_off")?,
        meta_len: to_usize(read_u64(bytes, H_META_LEN)?, "meta_len")?,
        pool_off: to_usize(read_u64(bytes, H_POOL_OFF)?, "pool_off")?,
        pool_len: to_usize(read_u64(bytes, H_POOL_LEN)?, "pool_len")?,
        dirs_off: to_usize(read_u64(bytes, H_DIRS_OFF)?, "dirs_off")?,
        dirs_count: to_usize(read_u64(bytes, H_DIRS_COUNT)?, "dirs_count")?,
        files_off: to_usize(read_u64(bytes, H_FILES_OFF)?, "files_off")?,
        files_count: to_usize(read_u64(bytes, H_FILES_COUNT)?, "files_count")?,
        recent_off: to_usize(read_u64(bytes, H_RECENT_OFF)?, "recent_off")?,
        recent_count: to_usize(read_u64(bytes, H_RECENT_COUNT)?, "recent_count")?,
        content_hash: read_u64(bytes, H_CONTENT_HASH)?,
    };
    if read_u32(bytes, H_FLAGS)? & !1 != 0 {
        return Err(invalid_data("unsupported v5 header flags"));
    }

    for (off, label) in [
        (layout.meta_off, "meta_off"),
        (layout.pool_off, "pool_off"),
        (layout.dirs_off, "dirs_off"),
        (layout.files_off, "files_off"),
        (layout.recent_off, "recent_off"),
    ] {
        if off % 8 != 0 || off < V5_HEADER_LEN {
            return Err(invalid_data(format!("{label} is not 8-byte aligned")));
        }
    }
    if layout.dirs_count >= NO_PARENT as usize {
        return Err(invalid_data("dir_count exceeds NO_PARENT sentinel"));
    }

    let dirs_bytes = layout
        .dirs_count
        .checked_mul(MAPPED_DIR_NODE_BYTES)
        .ok_or_else(|| invalid_data("dirs section size overflow"))?;
    let files_bytes = layout
        .files_count
        .checked_mul(MAPPED_FILE_NODE_BYTES)
        .ok_or_else(|| invalid_data("files section size overflow"))?;
    let recent_bytes = layout
        .recent_count
        .checked_mul(MAPPED_RECENT_BYTES)
        .ok_or_else(|| invalid_data("recent section size overflow"))?;

    let end_of = |off: usize, len: usize| {
        off.checked_add(len)
            .ok_or_else(|| invalid_data("section range overflow"))
    };
    let meta_end = end_of(layout.meta_off, layout.meta_len)?;
    let pool_end = end_of(layout.pool_off, layout.pool_len)?;
    let dirs_end = end_of(layout.dirs_off, dirs_bytes)?;
    let files_end = end_of(layout.files_off, files_bytes)?;
    let recent_end = end_of(layout.recent_off, recent_bytes)?;

    if meta_end > layout.pool_off
        || pool_end > layout.dirs_off
        || dirs_end > layout.files_off
        || files_end > layout.recent_off
        || recent_end != bytes.len()
    {
        return Err(invalid_data("v5 sections overlap or exceed file length"));
    }

    let meta_slice = &bytes[layout.meta_off..meta_end];
    let pool_slice = &bytes[layout.pool_off..pool_end];
    let dirs_slice = &bytes[layout.dirs_off..dirs_end];
    let files_slice = &bytes[layout.files_off..files_end];
    let recent_slice = &bytes[layout.recent_off..recent_end];

    if compute_content_hash(
        meta_slice,
        pool_slice,
        dirs_slice,
        files_slice,
        recent_slice,
    ) != layout.content_hash
    {
        return Err(invalid_data("v5 content checksum mismatch"));
    }

    let meta = decode_meta(meta_slice)?;
    if meta.regular_file_count > layout.files_count {
        return Err(invalid_data("regular file count exceeds file slots"));
    }
    if std::str::from_utf8(pool_slice).is_err() {
        return Err(invalid_data("string pool is not valid UTF-8"));
    }

    // Validate all directory records in parallel chunks.
    let dir_err = validate_dir_chunks(dirs_slice, layout.pool_len, pool_slice, layout.dirs_count);
    if let Some(err) = dir_err {
        return Err(err);
    }
    // Validate all file records in parallel chunks.
    let file_err =
        validate_file_chunks(files_slice, layout.pool_len, pool_slice, layout.dirs_count);
    if let Some(err) = file_err {
        return Err(err);
    }

    // Validate sparse recent records: strictly increasing file_idx < files_count.
    let mut prev: Option<u32> = None;
    for i in 0..layout.recent_count {
        let base = i * MAPPED_RECENT_BYTES;
        let fidx = read_u32(recent_slice, base)?;
        if fidx as u64 >= layout.files_count as u64 {
            return Err(invalid_data("recent file_idx out of bounds"));
        }
        if let Some(p) = prev
            && p >= fidx
        {
            return Err(invalid_data("recent records are not strictly ordered"));
        }
        prev = Some(fidx);
        let _ = read_i64(recent_slice, base + 8)?;
    }

    Ok((layout, meta))
}

fn check_span(pool: &[u8], name_off: u32, name_len: u16) -> Result<(), ()> {
    let start = name_off as usize;
    let end = start.checked_add(name_len as usize).ok_or(())?;
    if end > pool.len() {
        return Err(());
    }
    let s = pool.get(start..end).ok_or(())?;
    // Must start and end on UTF-8 char boundaries.
    std::str::from_utf8(s).map_err(|_| ())?;
    Ok(())
}

fn validate_dir_chunks(
    dirs: &[u8],
    pool_len: usize,
    pool: &[u8],
    dir_count: usize,
) -> Option<io::Error> {
    const CHUNK: usize = 16_384;
    let errors: Vec<io::Error> = crate::engine::SEARCH_RAYON_POOL.install(|| {
        dirs.par_chunks(CHUNK * MAPPED_DIR_NODE_BYTES)
            .enumerate()
            .flat_map(|(chunk_idx, chunk)| {
                let base_node = chunk_idx * CHUNK;
                let mut err = None;
                for (i, rec) in chunk
                    .as_chunks::<MAPPED_DIR_NODE_BYTES>()
                    .0
                    .iter()
                    .enumerate()
                {
                    let idx = base_node + i;
                    let Ok(parent) = read_u32(rec, 0) else {
                        err = Some(invalid_data("bad dir record"));
                        break;
                    };
                    let Ok(name_off) = read_u32(rec, 4) else {
                        err = Some(invalid_data("bad dir record"));
                        break;
                    };
                    let Ok(name_len) = read_u16(rec, 8) else {
                        err = Some(invalid_data("bad dir record"));
                        break;
                    };
                    if (parent != NO_PARENT && parent as usize >= dir_count)
                        || parent as usize == idx
                        || (name_off as usize) > pool_len
                        || check_span(pool, name_off, name_len).is_err()
                    {
                        err = Some(invalid_data("dir node failed bounds/parent validation"));
                        break;
                    }
                }
                err
            })
            .collect()
    });
    errors.into_iter().next()
}

fn validate_file_chunks(
    files: &[u8],
    pool_len: usize,
    pool: &[u8],
    dir_count: usize,
) -> Option<io::Error> {
    const CHUNK: usize = 16_384;
    let errors: Vec<io::Error> = crate::engine::SEARCH_RAYON_POOL.install(|| {
        files
            .par_chunks(CHUNK * MAPPED_FILE_NODE_BYTES)
            .flat_map(|chunk| {
                let mut err = None;
                for rec in chunk.as_chunks::<MAPPED_FILE_NODE_BYTES>().0 {
                    let Ok(parent) = read_u32(rec, 4) else {
                        err = Some(invalid_data("bad file record"));
                        break;
                    };
                    let Ok(name_off) = read_u32(rec, 8) else {
                        err = Some(invalid_data("bad file record"));
                        break;
                    };
                    let Ok(name_len) = read_u16(rec, 12) else {
                        err = Some(invalid_data("bad file record"));
                        break;
                    };
                    if (parent != NO_PARENT && parent as usize >= dir_count)
                        || (name_off as usize) > pool_len
                        || check_span(pool, name_off, name_len).is_err()
                    {
                        err = Some(invalid_data("file node failed bounds/parent validation"));
                        break;
                    }
                }
                err
            })
            .collect()
    });
    errors.into_iter().next()
}

/// Cheap structural check on re-mapping a previously validated immutable generation file.
fn verify_header_matches(bytes: &[u8], expected: &V5Layout) -> bool {
    if bytes.len() < V5_HEADER_LEN
        || &bytes[H_MAGIC..H_MAGIC + 8] != MAPPED_MAGIC
        || read_u32(bytes, H_VERSION).ok() != Some(MAPPED_VERSION)
    {
        return false;
    }
    let fields = [
        (H_SAVED_AT, expected.saved_at_ts as u64),
        (H_EXCL_HASH, expected.exclusion_hash),
        (H_META_OFF, expected.meta_off as u64),
        (H_META_LEN, expected.meta_len as u64),
        (H_POOL_OFF, expected.pool_off as u64),
        (H_POOL_LEN, expected.pool_len as u64),
        (H_DIRS_OFF, expected.dirs_off as u64),
        (H_DIRS_COUNT, expected.dirs_count as u64),
        (H_FILES_OFF, expected.files_off as u64),
        (H_FILES_COUNT, expected.files_count as u64),
        (H_RECENT_OFF, expected.recent_off as u64),
        (H_RECENT_COUNT, expected.recent_count as u64),
        (H_CONTENT_HASH, expected.content_hash),
    ];
    fields
        .iter()
        .all(|&(off, want)| read_u64(bytes, off).ok() == Some(want))
}

static NEXT_MAPPED_STORE_ID: AtomicU64 = AtomicU64::new(1 << 63);

type LookupCache<T> = Mutex<Option<(u64, usize, Arc<T>)>>;

#[derive(Default)]
struct OverlayMasks {
    masked_dirs: Vec<bool>,
    prefix_entries: HashMap<u32, Vec<String>>,
    exact_files: HashMap<u32, Vec<String>>,
}

/// Immutable on-disk v5 base store. Only a small header/metadata struct stays on heap;
/// the heavy arrays live inside an `RwLock<Option<Arc<ReadOnlyFileMapping>>>` that can be
/// unmapped when idle and remapped in microseconds on demand.
pub struct MappedIndexStore {
    pub store_id: u64,
    pub file_path: PathBuf,
    pub roots: Vec<PathBuf>,
    pub exclusion_hash: u64,
    pub volume_keys: Vec<String>,
    pub explicit_root_keys: Vec<String>,
    pub file_count: usize,
    pub dir_count: usize,
    pub saved_at_ts: i64,
    pub(crate) layout: V5Layout,
    mapping: RwLock<Option<Arc<ReadOnlyFileMapping>>>,
    file_path_bloom: Box<[u64]>,
    app_files_cache: LookupCache<HashSet<usize>>,
    mru_boost_cache: LookupCache<HashMap<usize, i64>>,
    overlay_masks_cache: Mutex<Option<(u64, Arc<OverlayMasks>)>>,
}

impl std::fmt::Debug for MappedIndexStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedIndexStore")
            .field("file_path", &self.file_path)
            .field("roots", &self.roots)
            .field("file_count", &self.file_count)
            .field("dir_count", &self.dir_count)
            .field("saved_at_ts", &self.saved_at_ts)
            .field("is_mapped", &self.is_mapped())
            .finish()
    }
}

impl MappedIndexStore {
    /// Opens a v5 generation file, memory-maps it, and runs full structural validation.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file_path = path.as_ref().to_path_buf();
        let mapping = ReadOnlyFileMapping::open(&file_path)?;
        let (layout, meta) = parse_and_validate(mapping.as_bytes())?;
        let file_path_bloom =
            build_file_path_bloom(mapping.as_bytes(), &layout, meta.regular_file_count);
        Ok(Self {
            store_id: NEXT_MAPPED_STORE_ID.fetch_add(1, Ordering::Relaxed),
            file_path,
            roots: meta.roots,
            exclusion_hash: layout.exclusion_hash,
            volume_keys: meta.volume_keys,
            explicit_root_keys: meta.explicit_root_keys,
            file_count: meta.regular_file_count,
            dir_count: layout.dirs_count,
            saved_at_ts: layout.saved_at_ts,
            layout,
            mapping: RwLock::new(Some(Arc::new(mapping))),
            file_path_bloom,
            app_files_cache: Mutex::new(None),
            mru_boost_cache: Mutex::new(None),
            overlay_masks_cache: Mutex::new(None),
        })
    }

    /// Checks immutable base membership even while the OS mapping is released.
    pub(crate) fn probably_contains_file(&self, normalized_path_key: &str) -> bool {
        let mut hash = FilePathHash::EMPTY;
        hash.extend(normalized_path_key.bytes());
        hash.bits(self.file_path_bloom.len() * 64)
            .all(|bit| self.file_path_bloom[bit / 64] & (1u64 << (bit % 64)) != 0)
    }

    /// Verifies a possible hit without retaining a mapping of an idle base.
    pub(crate) fn contains_exact_file(&self, normalized_path_key: &str) -> bool {
        if !self.probably_contains_file(normalized_path_key) {
            return false;
        }

        let mapping = match self.current_mapping() {
            Some(mapping) => mapping,
            None => {
                let Ok(mapping) = ReadOnlyFileMapping::open(&self.file_path) else {
                    // Keep the shadow if the generation cannot be inspected.
                    return true;
                };
                let expected_len =
                    self.layout.recent_off + self.layout.recent_count * MAPPED_RECENT_BYTES;
                if mapping.as_bytes().len() != expected_len
                    || !verify_header_matches(mapping.as_bytes(), &self.layout)
                {
                    return true;
                }
                Arc::new(mapping)
            }
        };
        let bytes = mapping.as_bytes();
        let pool = &bytes[self.layout.pool_range()];
        let (parent_key, file_name_key) = parent_and_name(normalized_path_key);
        let parent_id = if parent_key.is_empty() {
            NO_PARENT
        } else {
            let mut found = None;
            let mut raw = String::new();
            let mut normalized = String::new();
            visit_mapped_directory_paths(bytes, &self.layout, pool, |path, id| {
                write_file_parent_prefix(path, &mut raw, &mut normalized);
                if normalized == parent_key
                    || (!parent_key.ends_with('/')
                        && normalized.strip_suffix('/') == Some(parent_key))
                {
                    found = Some(id);
                    return false;
                }
                true
            });
            let Some(id) = found else {
                return false;
            };
            id
        };

        let (records, _) = bytes[self.layout.files_off
            ..self.layout.files_off + self.layout.files_count * MAPPED_FILE_NODE_BYTES]
            .as_chunks::<MAPPED_FILE_NODE_BYTES>();
        records.iter().any(|record| {
            let node = decode_mapped_file(record);
            if node.parent != parent_id || node.is_dir() {
                return false;
            }
            let name = mapped_pool_str(pool, node.name_off, node.name_len);
            if parent_id == NO_PARENT {
                normalize_dir_key(name) == file_name_key
            } else {
                name_matches(name.trim_end(), file_name_key)
            }
        })
    }

    /// Total `FileNode` slots in the base (includes folder entries).
    pub fn file_slots_count(&self) -> usize {
        self.layout.files_count
    }

    /// Returns `true` while an OS mapping handle is currently held.
    pub fn is_mapped(&self) -> bool {
        self.mapping.read().is_some()
    }

    /// Returns the currently held mapping without remapping an idle/unmapped file.
    pub(crate) fn current_mapping(&self) -> Option<Arc<ReadOnlyFileMapping>> {
        self.mapping.read().clone()
    }

    /// Immediately releases the OS file mapping and query caches.
    /// In-flight queries holding an `Arc<ReadOnlyFileMapping>` finish safely; the OS
    /// pages are released as soon as the last reference drops.
    pub fn unmap(&self) {
        let mut mapping = self.mapping.write();
        if mapping.take().is_some() {
            *self.app_files_cache.lock() = None;
            *self.mru_boost_cache.lock() = None;
            *self.overlay_masks_cache.lock() = None;
        }
    }

    /// Returns the live mapping, re-mapping from `file_path` if currently unmapped.
    pub fn ensure_mapped(&self) -> io::Result<Arc<ReadOnlyFileMapping>> {
        if let Some(existing) = self.mapping.read().clone() {
            return Ok(existing);
        }
        let mut slot = self.mapping.write();
        if let Some(existing) = slot.as_ref() {
            return Ok(Arc::clone(existing));
        }
        let fresh = Arc::new(ReadOnlyFileMapping::open(&self.file_path)?);
        if !verify_header_matches(fresh.as_bytes(), &self.layout) {
            return Err(invalid_data("v5 file changed on disk before re-mapping"));
        }
        *slot = Some(Arc::clone(&fresh));
        Ok(fresh)
    }

    #[cfg(test)]
    fn dir_key_map(&self) -> Option<Arc<HashMap<String, u32>>> {
        let mapping = self.current_mapping()?;
        let delta = DeltaOverlay::new();
        let view = MappedBaseView::new(self, &mapping, &delta).ok()?;
        let mut map = HashMap::new();
        view.visit_directory_keys(&mut |key, id| {
            map.entry(key.to_owned()).or_insert(id);
            true
        });
        Some(Arc::new(map))
    }

    pub(crate) fn matching_directory_keys(
        &self,
        target_keys: &HashSet<String>,
    ) -> Option<HashMap<String, u32>> {
        let mapping = self.current_mapping()?;
        let empty_delta = DeltaOverlay::new();
        let view = MappedBaseView::new_uncached(self, &mapping, &empty_delta).ok()?;
        Some(view.collect_target_dirs(target_keys))
    }

    /// Removes older `index-*.v5` generation files in the same directory (best-effort).
    ///
    /// Files still mapped by an in-flight reader are protected by Windows sharing flags
    /// and simply skipped until a later cleanup pass.
    pub fn cleanup_other_generations(&self) {
        if let Some(parent) = self.file_path.parent() {
            cleanup_other_generations(parent, &self.file_path);
        }
    }

    /// Lists `index-<gen>.v5` files in `mmap_dir` as `(generation, path)`, newest first.
    pub fn list_generation_files(mmap_dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(mmap_dir) {
            Ok(e) => e,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(err) => return Err(err),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Some(gen_no) = generation_from_path(&path) {
                out.push((gen_no, path));
            }
        }
        out.sort_by_key(|(gen_no, _)| std::cmp::Reverse(*gen_no));
        Ok(out)
    }

    /// Loads the newest valid `index-*.v5` matching `exclusion_hash` (and `roots` when
    /// `roots` is non-empty, `volume_keys` when `volume_keys` is non-empty).
    pub fn open_latest_matching(
        mmap_dir: &Path,
        exclusion_hash: u64,
        roots: &[PathBuf],
        volume_keys: &[String],
    ) -> io::Result<Option<Self>> {
        let candidates = Self::list_generation_files(mmap_dir)?;
        for (_, path) in candidates {
            match Self::open(&path) {
                Ok(store) => {
                    if store.exclusion_hash != exclusion_hash {
                        continue;
                    }
                    if !roots.is_empty()
                        && crate::snapshot::normalize_root_set(&store.roots)
                            != crate::snapshot::normalize_root_set(roots)
                    {
                        continue;
                    }
                    if !volume_keys.is_empty() && !store.volume_keys.is_empty() {
                        let mut want = volume_keys.to_vec();
                        want.sort_unstable();
                        let mut got = store.volume_keys.clone();
                        got.sort_unstable();
                        if want != got {
                            continue;
                        }
                    }
                    return Ok(Some(store));
                }
                Err(_) => continue,
            }
        }
        Ok(None)
    }
}

fn generation_from_path(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("index-")?.strip_suffix(".v5")?;
    stem.parse::<u64>().ok()
}

fn cleanup_other_generations(dir: &Path, keep: &Path) {
    let Some(keep_generation) = generation_from_path(keep) else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if generation_from_path(&path).is_some_and(|generation| generation < keep_generation)
            && path.is_file()
        {
            let _ = fs::remove_file(&path);
        }
    }
}

fn mapped_dir_node(bytes: &[u8], layout: &V5Layout, idx: usize) -> Option<DirNode> {
    if idx >= layout.dirs_count {
        return None;
    }
    let base = layout.dirs_off + idx * MAPPED_DIR_NODE_BYTES;
    let rec = bytes.get(base..base + MAPPED_DIR_NODE_BYTES)?;
    Some(DirNode {
        parent: u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]),
        name_off: u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]),
        name_len: u16::from_le_bytes([rec[8], rec[9]]),
        flags: rec[10],
        alive: true,
    })
}

fn decode_mapped_file(rec: &[u8]) -> FileNode {
    FileNode {
        search_letters: u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]),
        parent: u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]),
        name_off: u32::from_le_bytes([rec[8], rec[9], rec[10], rec[11]]),
        name_len: u16::from_le_bytes([rec[12], rec[13]]),
        flags_cat: u16::from_le_bytes([rec[14], rec[15]]) | FLAG_ALIVE_U16,
    }
}

fn visit_mapped_directory_paths(
    bytes: &[u8],
    layout: &V5Layout,
    pool: &[u8],
    mut f: impl FnMut(&str, u32) -> bool,
) -> bool {
    let dir_len = layout.dirs_count;
    if dir_len == 0 {
        return true;
    }
    let mut first_child = vec![NO_PARENT; dir_len];
    let mut next_sibling = vec![NO_PARENT; dir_len];
    let mut root_heads = Vec::new();
    for (i, slot) in next_sibling.iter_mut().enumerate() {
        let Some(d) = mapped_dir_node(bytes, layout, i) else {
            continue;
        };
        let p = d.parent;
        if p != NO_PARENT && (p as usize) < dir_len && p as usize != i {
            *slot = first_child[p as usize];
            first_child[p as usize] = i as u32;
        } else {
            root_heads.push(i as u32);
        }
    }

    let mut visited = vec![false; dir_len];
    let mut buf = String::new();
    let mut children_buf: Vec<u32> = Vec::new();
    let mut stack: Vec<(u32, usize)> = root_heads.into_iter().map(|id| (id, 0)).collect();
    while let Some((id, plen)) = stack.pop() {
        let iu = id as usize;
        if iu >= dir_len || visited[iu] {
            continue;
        }
        visited[iu] = true;
        let Some(d) = mapped_dir_node(bytes, layout, iu) else {
            continue;
        };
        if d.parent != NO_PARENT && (d.parent as usize) < dir_len && plen == 0 {
            continue;
        }
        buf.truncate(plen.min(buf.len()));
        let name = mapped_pool_str(pool, d.name_off, d.name_len);
        if buf.is_empty() {
            buf.push_str(name);
        } else {
            append_segment(&mut buf, name);
        }
        if !f(&buf, id) {
            return false;
        }
        let next_buf_len = buf.len();
        children_buf.clear();
        let mut c = first_child[iu];
        while c != NO_PARENT {
            let cu = c as usize;
            if cu < dir_len && !visited[cu] {
                children_buf.push(c);
            }
            c = next_sibling[cu];
        }
        for &child in children_buf.iter().rev() {
            stack.push((child, next_buf_len));
        }
    }
    true
}

#[derive(Clone, Copy)]
struct FilePathHash(u64, u64);

impl FilePathHash {
    const EMPTY: Self = Self(0xcbf2_9ce4_8422_2325, 0x9e37_79b9_7f4a_7c15);

    fn extend(&mut self, bytes: impl IntoIterator<Item = u8>) {
        for byte in bytes {
            let byte = u64::from(byte);
            self.0 = (self.0 ^ byte).wrapping_mul(0x0000_0100_0000_01b3);
            self.1 = (self.1 ^ byte).wrapping_mul(0x9e37_79b1_85eb_ca87);
        }
    }

    fn bits(self, bit_count: usize) -> impl Iterator<Item = usize> {
        let start = mix_path_hash(self.0);
        let step = mix_path_hash(self.1) | 1;
        (0..7u64)
            .map(move |i| (start.wrapping_add(i.wrapping_mul(step)) % bit_count as u64) as usize)
    }
}

fn mix_path_hash(mut hash: u64) -> u64 {
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

fn write_bloom_path_key(path: &str, out: &mut String) {
    // The normalizer treats both initial separators as a UNC prefix
    // after folding slash styles. Keep mixed-style prefixes equivalent too.
    let start = path.trim_start();
    if start.starts_with("/\\") || start.starts_with("\\/") {
        *out = normalize_dir_key(path);
    } else {
        write_normalized_key_into(path, out);
    }
}

fn write_file_parent_prefix(path: &str, raw: &mut String, normalized: &mut String) {
    if path.is_empty() {
        normalized.clear();
        return;
    }
    // Keep the separator and any directory whitespace preceding it.
    raw.clear();
    raw.push_str(path);
    append_segment(raw, "x");
    write_bloom_path_key(raw, normalized);
    normalized.pop();
}

fn build_file_path_bloom(bytes: &[u8], layout: &V5Layout, file_count: usize) -> Box<[u64]> {
    let mut bloom =
        vec![0u64; file_count.saturating_mul(10).max(2048).div_ceil(64)].into_boxed_slice();
    let bit_count = bloom.len() * 64;
    let pool = &bytes[layout.pool_range()];
    let mut parents = vec![None; layout.dirs_count];
    let mut raw = String::new();
    let mut normalized = String::new();
    visit_mapped_directory_paths(bytes, layout, pool, |path, id| {
        write_file_parent_prefix(path, &mut raw, &mut normalized);
        let mut hash = FilePathHash::EMPTY;
        hash.extend(normalized.bytes());
        parents[id as usize] = Some(hash);
        true
    });

    let (records, _) = bytes
        [layout.files_off..layout.files_off + layout.files_count * MAPPED_FILE_NODE_BYTES]
        .as_chunks::<MAPPED_FILE_NODE_BYTES>();
    for rec in records {
        let node = decode_mapped_file(rec);
        if node.is_dir() {
            continue;
        }
        let name = mapped_pool_str(pool, node.name_off, node.name_len);
        let mut hash = FilePathHash::EMPTY;
        if node.parent == NO_PARENT {
            write_bloom_path_key(name, &mut normalized);
            hash.extend(normalized.bytes());
        } else if let Some(parent) = parents[node.parent as usize] {
            let leaf = name.trim_end();
            if leaf.is_empty() || leaf.contains(['/', '\\']) {
                // Handle older records with a non-leaf name using full normalization.
                raw = mapped_materialize_dir(bytes, layout, node.parent)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                if raw.is_empty() {
                    raw.push_str(name);
                } else {
                    append_segment(&mut raw, name);
                }
                write_bloom_path_key(&raw, &mut normalized);
                hash.extend(normalized.bytes());
            } else {
                hash = parent;
                if leaf.is_ascii() {
                    hash.extend(leaf.bytes().map(|byte| byte.to_ascii_lowercase()));
                } else {
                    hash.extend(leaf.to_lowercase().bytes());
                }
            }
        } else {
            // An unreachable parent cannot safely rule out membership.
            bloom.fill(u64::MAX);
            break;
        }
        for bit in hash.bits(bit_count) {
            bloom[bit / 64] |= 1u64 << (bit % 64);
        }
    }
    bloom
}

fn mapped_pool_str(pool: &[u8], off: u32, len: u16) -> &str {
    let start = off as usize;
    let Some(end) = start.checked_add(len as usize) else {
        return "";
    };
    pool.get(start..end)
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("")
}

fn mapped_materialize_dir(
    bytes: &[u8],
    layout: &V5Layout,
    mut dir_id: u32,
) -> io::Result<Option<String>> {
    let pool = bytes
        .get(layout.pool_range())
        .ok_or_else(|| invalid_data("pool slice out of bounds"))?;
    let mut segments: Vec<&str> = Vec::new();
    let mut steps = 0usize;
    while dir_id != NO_PARENT {
        if steps > layout.dirs_count {
            // Cycle guard: never loop forever on a corrupt parent chain.
            return Ok(None);
        }
        steps += 1;
        let Some(dir) = mapped_dir_node(bytes, layout, dir_id as usize) else {
            return Ok(None);
        };
        segments.push(mapped_pool_str(pool, dir.name_off, dir.name_len));
        dir_id = dir.parent;
    }
    if dir_id == NO_PARENT && segments.is_empty() {
        return Ok(None);
    }
    let mut out = String::new();
    for seg in segments.into_iter().rev() {
        if out.is_empty() {
            out.push_str(seg);
        } else {
            append_segment(&mut out, seg);
        }
    }
    Ok(Some(out))
}

/// Minimal incremental delta layer applied on top of an immutable [`MappedIndexStore`].
///
/// Background `notify` updates write ONLY here and never call `ensure_mapped()`, so an
/// unmapped idle base stays unmapped until an interactive query needs it.
pub struct DeltaOverlay {
    /// Bitset of base file slots hidden from search (`idx / 64` word, bit `idx % 64`).
    pub tombstones: Vec<u64>,
    pub tombstone_count: usize,
    pub masked_base_files: usize,
    pub masked_base_dirs: usize,
    pub revision: u64,
    pub(crate) prefix_counts_dirty: bool,
    /// Only post-scan added/modified entries (and synced launcher apps).
    pub overlay_store: IndexStore,
    /// Normalized lowercase path prefixes masked in Base (subtree shadow only).
    pub removed_dir_prefixes: Vec<String>,
    /// Exact normalized file paths masked in Base (single-file upserts/deletes).
    pub removed_exact_paths: HashSet<String>,
    /// True once accumulated mutations exceed [`DELTA_COMPACTION_THRESHOLD`].
    pub needs_compaction: bool,
    /// Total accumulated mutations recorded on this overlay.
    pub changed_entries: usize,
}

impl Default for DeltaOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl DeltaOverlay {
    pub fn new() -> Self {
        Self {
            tombstones: Vec::new(),
            tombstone_count: 0,
            masked_base_files: 0,
            masked_base_dirs: 0,
            revision: 0,
            prefix_counts_dirty: false,
            overlay_store: IndexStore::new(),
            removed_dir_prefixes: Vec::new(),
            removed_exact_paths: HashSet::new(),
            needs_compaction: false,
            changed_entries: 0,
        }
    }

    pub fn is_tombstoned(&self, idx: usize) -> bool {
        self.tombstones
            .get(idx / 64)
            .is_some_and(|word| (word & (1u64 << (idx % 64))) != 0)
    }

    /// Sets a tombstone bit for a base file slot; returns `true` if newly set.
    pub fn tombstone_index(&mut self, idx: usize) -> bool {
        if idx >= (NO_PARENT as usize).saturating_mul(8) {
            return false;
        }
        let word = idx / 64;
        let mask = 1u64 << (idx % 64);
        if word >= self.tombstones.len() {
            self.tombstones.resize(word + 1, 0);
        }
        if self.tombstones[word] & mask != 0 {
            return false;
        }
        self.tombstones[word] |= mask;
        self.tombstone_count += 1;
        self.prefix_counts_dirty |= !self.removed_dir_prefixes.is_empty();
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// Masks `path` (and its subtree when it is a directory) in the base view without
    /// touching or forcing a mapping of the base file.
    pub fn shadow_base_path(&mut self, path: &Path) {
        let key = normalize_dir_key(&path.to_string_lossy());
        self.shadow_prefix(&key);
    }

    /// Masks a single file path exactly in Base without shadowing sibling files.
    pub fn shadow_base_file(&mut self, path: &Path) {
        self.shadow_base_file_key(normalize_dir_key(&path.to_string_lossy()));
    }

    pub(crate) fn shadow_base_file_key(&mut self, key: String) {
        if key.is_empty()
            || crate::search::is_removed_prefix_match(&key, &self.removed_dir_prefixes)
        {
            return;
        }
        if self.removed_exact_paths.insert(key) {
            self.record_changes(1);
        }
    }

    /// Returns `true` when normalized `path_key` is masked by exact file or dir-prefix shadow.
    pub fn is_path_masked(&self, path_key: &str) -> bool {
        self.removed_exact_paths.contains(path_key)
            || crate::search::is_removed_prefix_match(path_key, &self.removed_dir_prefixes)
    }

    pub fn shadow_prefix(&mut self, normalized_key: &str) {
        if normalized_key.is_empty() {
            return;
        }
        if self
            .removed_dir_prefixes
            .iter()
            .any(|p| is_same_or_descendant(normalized_key, p))
        {
            self.record_changes(1);
            return;
        }
        self.removed_dir_prefixes
            .retain(|p| !is_same_or_descendant(p, normalized_key));
        self.removed_exact_paths
            .retain(|path| !is_same_or_descendant(path, normalized_key));
        self.removed_dir_prefixes.push(normalized_key.to_owned());
        self.prefix_counts_dirty = true;
        self.record_changes(1);
    }

    pub fn record_changes(&mut self, count: usize) {
        self.revision = self.revision.wrapping_add(1);
        self.changed_entries = self.changed_entries.saturating_add(count);
        if self.changed_entries > DELTA_COMPACTION_THRESHOLD {
            self.needs_compaction = true;
        }
    }

    pub fn clear(&mut self) {
        self.tombstones.clear();
        self.tombstone_count = 0;
        self.masked_base_files = 0;
        self.masked_base_dirs = 0;
        self.prefix_counts_dirty = false;
        self.revision = self.revision.wrapping_add(1);
        self.overlay_store = IndexStore::new();
        self.removed_dir_prefixes.clear();
        self.removed_exact_paths.clear();
        self.needs_compaction = false;
        self.changed_entries = 0;
    }
}

struct DirMeta {
    parent: u32,
    name_off: u32,
    name_len: u16,
    flags: u8,
    search_letters: u32,
    modified_ts: i64,
}

struct PartWriters {
    pool: BufWriter<File>,
    dirs: BufWriter<File>,
    files: BufWriter<File>,
    recent: BufWriter<File>,
}

/// Streams scanned entries directly into disk part files with `BufWriter`, keeping only a
/// directory path -> `dir_id` map in memory. `finish` assembles and `sync_all()`s an
/// immutable `index-<gen>.v5` generation file, removes `.part` files, and opens it.
pub struct StreamingV5Builder {
    mmap_dir: PathBuf,
    staging_dir: PathBuf,
    generation: u64,
    saved_at_ts: i64,
    exclusion_hash: u64,
    roots: Vec<PathBuf>,
    volume_keys: Vec<String>,
    explicit_root_keys: Vec<String>,
    dir_map: HashMap<String, u32>,
    dirs_meta: Vec<DirMeta>,
    parts: Option<PartWriters>,
    pool_len: u64,
    file_slots: u64,
    regular_file_count: u64,
    recent_count: u64,
    recent_cutoff: i64,
    finished: bool,
}

impl StreamingV5Builder {
    pub fn new(
        mmap_dir: &Path,
        generation: u64,
        saved_at_ts: i64,
        exclusion_hash: u64,
    ) -> io::Result<Self> {
        fs::create_dir_all(mmap_dir)?;
        let mut staging_dir =
            mmap_dir.join(format!(".v5-build-{}-{}", generation, std::process::id()));
        let mut nonce = 0u32;
        while staging_dir.exists() {
            nonce = nonce.wrapping_add(1);
            staging_dir = mmap_dir.join(format!(
                ".v5-build-{}-{}-{nonce}",
                generation,
                std::process::id()
            ));
        }
        fs::create_dir(&staging_dir)?;

        let open_part = |name: &str| -> io::Result<BufWriter<File>> {
            File::create(staging_dir.join(name)).map(|f| BufWriter::with_capacity(256 * 1024, f))
        };
        let parts = PartWriters {
            pool: open_part("pool.part")?,
            dirs: open_part("dirs.part")?,
            files: open_part("files.part")?,
            recent: open_part("recent.part")?,
        };

        let base_ts = if saved_at_ts > 0 {
            saved_at_ts
        } else {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64)
        };
        Ok(Self {
            mmap_dir: mmap_dir.to_path_buf(),
            staging_dir,
            generation,
            saved_at_ts,
            exclusion_hash,
            roots: Vec::new(),
            volume_keys: Vec::new(),
            explicit_root_keys: Vec::new(),
            dir_map: HashMap::new(),
            dirs_meta: Vec::new(),
            parts: Some(parts),
            pool_len: 0,
            file_slots: 0,
            regular_file_count: 0,
            recent_count: 0,
            recent_cutoff: base_ts.saturating_sub(MAPPED_RECENT_WINDOW_SECS),
            finished: false,
        })
    }

    /// Generation number used for the `index-<gen>.v5` filename.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn set_metadata(
        &mut self,
        roots: &[PathBuf],
        volume_keys: &[String],
        explicit_root_keys: &[String],
    ) {
        self.roots = roots.to_vec();
        self.volume_keys = volume_keys.to_vec();
        self.explicit_root_keys = explicit_root_keys.to_vec();
    }

    fn parts_mut(&mut self) -> io::Result<&mut PartWriters> {
        self.parts
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "builder already finished"))
    }

    fn intern_pool(&mut self, name: &str) -> io::Result<(u32, u16)> {
        let mut end = name.len().min(u16::MAX as usize);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let s = &name[..end];
        if self.pool_len + s.len() as u64 > u64::from(u32::MAX) {
            return Err(invalid_data(
                "v5 string pool exceeds 4 GiB u32 offset space",
            ));
        }
        let off = self.pool_len as u32;
        self.parts_mut()?.pool.write_all(s.as_bytes())?;
        self.pool_len += s.len() as u64;
        Ok((off, s.len() as u16))
    }

    fn dir_seg_and_parent(path: &Path) -> (String, Option<&Path>) {
        let seg = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned()),
            _ => path.to_string_lossy().into_owned(),
        };
        (seg, path.parent().filter(|p| !p.as_os_str().is_empty()))
    }

    fn ensure_dir_with_attrs(
        &mut self,
        dir_path: &Path,
        is_hidden: bool,
        is_system: bool,
        modified_ts: i64,
        explicit_attrs: bool,
    ) -> io::Result<u32> {
        if dir_path.as_os_str().is_empty() {
            return Ok(NO_PARENT);
        }
        let mut ancestors: Vec<&Path> = dir_path
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        ancestors.reverse();

        let mut parent = NO_PARENT;
        let last_idx = ancestors.len().saturating_sub(1);
        for (idx, anc) in ancestors.into_iter().enumerate() {
            let key = normalize_dir_key(&anc.to_string_lossy());
            let (seg, _) = Self::dir_seg_and_parent(anc);
            let is_target = explicit_attrs && idx == last_idx;
            if let Some(&existing_id) = self.dir_map.get(&key) {
                if is_target {
                    let flags = build_flags(&seg, is_hidden, is_system, true);
                    if let Some(meta) = self.dirs_meta.get_mut(existing_id as usize) {
                        meta.flags = flags;
                        meta.modified_ts = modified_ts;
                    }
                }
                parent = existing_id;
                continue;
            }
            let (name_off, name_len) = self.intern_pool(&seg)?;
            let flags = if is_target {
                build_flags(&seg, is_hidden, is_system, true)
            } else {
                build_flags(&seg, false, false, true)
            };
            let id = self.dirs_meta.len() as u32;
            if id == NO_PARENT {
                return Err(invalid_data("too many directories for u32 ids"));
            }
            self.dirs_meta.push(DirMeta {
                parent,
                name_off,
                name_len,
                flags,
                search_letters: name_letters(&seg),
                modified_ts: if is_target { modified_ts } else { 0 },
            });
            self.dir_map.insert(key, id);
            parent = id;
        }
        Ok(parent)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_file_record(
        &mut self,
        parent: u32,
        name: &str,
        category: FileCategory,
        is_hidden: bool,
        is_system: bool,
        modified_ts: i64,
        created_ts: Option<u64>,
        count_regular: bool,
    ) -> io::Result<()> {
        if self.file_slots >= u64::from(NO_PARENT) {
            return Err(invalid_data("file slot count exceeds u32 index space"));
        }
        let (name_off, name_len) = self.intern_pool(name)?;
        let is_dir = category == FileCategory::Folder;
        let flags = build_flags(name, is_hidden, is_system, is_dir);
        let flags_cat = pack_flags_cat(flags, category, true);
        let search_letters = name_letters(name);

        let mut rec = [0u8; MAPPED_FILE_NODE_BYTES];
        write_u32_le(&mut rec, 0, search_letters);
        write_u32_le(&mut rec, 4, parent);
        write_u32_le(&mut rec, 8, name_off);
        write_u16_le(&mut rec, 12, name_len);
        write_u16_le(&mut rec, 14, flags_cat);

        let created_i64 = created_ts.and_then(|c| i64::try_from(c).ok()).unwrap_or(0);
        let activity_ts = modified_ts.max(created_i64);
        let slots_idx =
            u32::try_from(self.file_slots).map_err(|_| invalid_data("file slot index overflow"))?;
        let is_recent = activity_ts > 0 && activity_ts >= self.recent_cutoff;
        {
            let parts = self.parts_mut()?;
            parts.files.write_all(&rec)?;
            if is_recent {
                let mut rrec = [0u8; MAPPED_RECENT_BYTES];
                write_u32_le(&mut rrec, 0, slots_idx);
                write_i64_le(&mut rrec, 8, activity_ts);
                parts.recent.write_all(&rrec)?;
            }
        }
        self.file_slots += 1;
        if count_regular && !is_dir {
            self.regular_file_count += 1;
        }
        if is_recent {
            self.recent_count += 1;
        }
        Ok(())
    }

    /// Streams a walker batch directly to `files.part`/`recent.part` without retaining files.
    pub(crate) fn push_scanned_dirs(&mut self, batch: &[ScannedDir]) -> io::Result<()> {
        for dir in batch {
            let dir_id = self.ensure_dir_with_attrs(
                &dir.path,
                dir.is_hidden,
                dir.is_system,
                dir.modified_ts,
                true,
            )?;
            for file in &dir.files {
                self.write_file_record(
                    dir_id,
                    &file.name,
                    file.category,
                    file.is_hidden,
                    file.is_system,
                    file.modified_ts,
                    file.created_ts,
                    true,
                )?;
            }
        }
        Ok(())
    }

    /// Public convenience API: pushes a single [`FileEntry`] into the streaming builder.
    pub fn push_entry(&mut self, entry: &FileEntry, created_ts: Option<u64>) -> io::Result<()> {
        if entry.is_dir {
            self.ensure_dir_with_attrs(
                Path::new(&entry.path),
                entry.is_hidden,
                entry.is_system,
                entry.modified_ts,
                true,
            )?;
            return Ok(());
        }
        let parent = Path::new(&entry.path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let parent_id = match parent {
            Some(p) => self.ensure_dir_with_attrs(&p, false, false, 0, false)?,
            None => NO_PARENT,
        };
        self.write_file_record(
            parent_id,
            &entry.name,
            entry.category,
            entry.is_hidden,
            entry.is_system,
            entry.modified_ts,
            created_ts,
            true,
        )
    }

    /// Assembles parts into `index-<gen>.v5`, calls `sync_all()`, removes `.part` staging
    /// files, and returns an opened & validated [`MappedIndexStore`].
    pub fn finish(mut self) -> io::Result<MappedIndexStore> {
        let folder_recs = {
            let parts = self.parts.as_mut().expect("builder parts available");
            parts.pool.flush()?;
            parts.files.flush()?;
            parts.recent.flush()?;
            parts.dirs.flush()?;

            for meta in &self.dirs_meta {
                let mut rec = [0u8; MAPPED_DIR_NODE_BYTES];
                write_u32_le(&mut rec, 0, meta.parent);
                write_u32_le(&mut rec, 4, meta.name_off);
                write_u16_le(&mut rec, 8, meta.name_len);
                rec[10] = meta.flags;
                parts.dirs.write_all(&rec)?;
            }
            parts.dirs.flush()?;

            let mut out = Vec::with_capacity(self.dirs_meta.len() * MAPPED_FILE_NODE_BYTES);
            for meta in &self.dirs_meta {
                push_u32(&mut out, meta.search_letters);
                push_u32(&mut out, meta.parent);
                push_u32(&mut out, meta.name_off);
                out.extend_from_slice(&meta.name_len.to_le_bytes());
                let flags_cat = pack_flags_cat(meta.flags, FileCategory::Folder, true);
                out.extend_from_slice(&flags_cat.to_le_bytes());
            }
            out
        };
        // Take & drop writers so all `.part` file handles are closed before reading/deleting.
        drop(self.parts.take());

        let meta_blob = encode_meta(
            &self.roots,
            &self.volume_keys,
            &self.explicit_root_keys,
            self.regular_file_count,
        );
        let dirs_count = self.dirs_meta.len();
        let dirs_part_len = dirs_count * MAPPED_DIR_NODE_BYTES;
        let files_part_len = self.file_slots as usize * MAPPED_FILE_NODE_BYTES;
        let files_total_count = dirs_count + self.file_slots as usize;
        if files_total_count >= NO_PARENT as usize {
            return Err(invalid_data("total file count exceeds u32 slot space"));
        }

        let meta_off = V5_HEADER_LEN;
        let pool_off = align8(meta_off + meta_blob.len())?;
        let pool_len = self.pool_len as usize;
        let dirs_off = align8(pool_off + pool_len)?;
        let dirs_total_bytes = dirs_part_len;
        let files_off = align8(dirs_off + dirs_total_bytes)?;
        let files_total_bytes = files_part_len + folder_recs.len();
        let recent_off = align8(files_off + files_total_bytes)?;
        let recent_bytes_len = self.recent_count as usize * MAPPED_RECENT_BYTES;
        let total_len = recent_off + recent_bytes_len;

        let part_path = |name: &str| self.staging_dir.join(name);
        let assemble = || -> io::Result<PathBuf> {
            let tmp_final = self
                .staging_dir
                .join(format!("index-{}.v5.assembling", self.generation));
            let file = File::create(&tmp_final)?;
            let mut writer = BufWriter::with_capacity(512 * 1024, file);
            writer.write_all(&[0u8; V5_HEADER_LEN])?;

            let zeros = [0u8; 8];
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            fn write_seg(
                writer: &mut BufWriter<File>,
                bytes: &[u8],
                hash: &mut u64,
            ) -> io::Result<()> {
                fnv_update(hash, bytes);
                writer.write_all(bytes)
            }
            fn copy_part(
                path: &Path,
                expected_len: u64,
                writer: &mut BufWriter<File>,
                hash: &mut u64,
            ) -> io::Result<()> {
                let f = File::open(path)?;
                let mut reader = BufReader::with_capacity(512 * 1024, f);
                let mut copied = 0u64;
                let mut buf = vec![0u8; 256 * 1024];
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    fnv_update(hash, &buf[..n]);
                    writer.write_all(&buf[..n])?;
                    copied += n as u64;
                }
                if copied != expected_len {
                    return Err(invalid_data("part file size changed during assembly"));
                }
                Ok(())
            }

            write_seg(&mut writer, &meta_blob, &mut hash)?;
            writer.write_all(&zeros[..(pool_off - meta_off - meta_blob.len())])?;

            copy_part(
                &part_path("pool.part"),
                self.pool_len,
                &mut writer,
                &mut hash,
            )?;
            let cur = writer.stream_position()?;
            if cur != pool_off as u64 + self.pool_len {
                return Err(invalid_data("pool part position mismatch"));
            }
            writer.write_all(&zeros[..(dirs_off - (pool_off + pool_len))])?;
            copy_part(
                &part_path("dirs.part"),
                dirs_part_len as u64,
                &mut writer,
                &mut hash,
            )?;
            writer.write_all(&zeros[..(files_off - (dirs_off + dirs_part_len))])?;
            copy_part(
                &part_path("files.part"),
                files_part_len as u64,
                &mut writer,
                &mut hash,
            )?;
            write_seg(&mut writer, &folder_recs, &mut hash)?;
            writer.write_all(&zeros[..(recent_off - (files_off + files_total_bytes))])?;
            copy_part(
                &part_path("recent.part"),
                recent_bytes_len as u64,
                &mut writer,
                &mut hash,
            )?;

            if writer.stream_position()? != total_len as u64 {
                return Err(invalid_data("assembled file length mismatch"));
            }

            let mut header = [0u8; V5_HEADER_LEN];
            header[H_MAGIC..H_MAGIC + 8].copy_from_slice(MAPPED_MAGIC);
            write_u32_le(&mut header, H_VERSION, MAPPED_VERSION);
            write_u32_le(&mut header, H_FLAGS, 1);
            write_i64_le(&mut header, H_SAVED_AT, self.saved_at_ts);
            write_u64_le(&mut header, H_EXCL_HASH, self.exclusion_hash);
            write_u64_le(&mut header, H_META_OFF, meta_off as u64);
            write_u64_le(&mut header, H_META_LEN, meta_blob.len() as u64);
            write_u64_le(&mut header, H_POOL_OFF, pool_off as u64);
            write_u64_le(&mut header, H_POOL_LEN, pool_len as u64);
            write_u64_le(&mut header, H_DIRS_OFF, dirs_off as u64);
            write_u64_le(&mut header, H_DIRS_COUNT, dirs_count as u64);
            write_u64_le(&mut header, H_FILES_OFF, files_off as u64);
            write_u64_le(&mut header, H_FILES_COUNT, files_total_count as u64);
            write_u64_le(&mut header, H_RECENT_OFF, recent_off as u64);
            write_u64_le(&mut header, H_RECENT_COUNT, self.recent_count);
            write_u64_le(&mut header, H_CONTENT_HASH, hash);

            writer.seek(SeekFrom::Start(0))?;
            writer.write_all(&header)?;
            writer.flush()?;
            let inner = writer.into_inner().map_err(|e| e.into_error())?;
            inner.sync_all()?;
            drop(inner);
            Ok(tmp_final)
        };

        let tmp_final = assemble()?;
        let final_path = self.mmap_dir.join(format!("index-{}.v5", self.generation));
        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        fs::rename(&tmp_final, &final_path)?;

        // Remove all `.part` temporary files and the staging directory.
        if let Err(err) = fs::remove_dir_all(&self.staging_dir) {
            tracing::warn!(error = %err, "failed to remove v5 staging directory");
        }

        self.finished = true;
        match MappedIndexStore::open(&final_path) {
            Ok(store) => Ok(store),
            Err(err) => {
                let _ = fs::remove_file(&final_path);
                Err(err)
            }
        }
    }
}

impl Drop for StreamingV5Builder {
    fn drop(&mut self) {
        // Drop writers (and close file handles) before removing `.part` files on Windows.
        drop(self.parts.take());
        if !self.finished {
            let _ = fs::remove_dir_all(&self.staging_dir);
        }
    }
}

/// Zero-copy read-only search view over a mapped v5 base plus `DeltaOverlay` tombstones.
/// Holds no apps (`apps_slice` is empty): launcher apps and incremental entries are
/// served by `DeltaOverlay::overlay_store` and merged at query level.
pub(crate) struct MappedBaseView<'a> {
    bytes: &'a [u8],
    pool: &'a [u8],
    layout: V5Layout,
    tombstones: &'a [u64],
    removed_prefixes: &'a [String],
    removed_exact_paths: &'a HashSet<String>,
    dedup_apps: &'a [crate::LauncherApp],
    store_ref: &'a MappedIndexStore,
    mapping: &'a Arc<ReadOnlyFileMapping>,
    delta_revision: u64,
    masks: Arc<OverlayMasks>,
}

impl<'a> MappedBaseView<'a> {
    pub(crate) fn new(
        store: &'a MappedIndexStore,
        mapping: &'a Arc<ReadOnlyFileMapping>,
        delta: &'a DeltaOverlay,
    ) -> io::Result<Self> {
        let mut view = Self::new_uncached(store, mapping, delta)?;
        if !view.has_overlay_masks() {
            return Ok(view);
        }
        let cache = &store.overlay_masks_cache;
        let cached = cache
            .lock()
            .as_ref()
            .filter(|(revision, _)| *revision == delta.revision)
            .map(|(_, masks)| Arc::clone(masks));
        view.masks = if let Some(masks) = cached {
            masks
        } else {
            let masks = Arc::new(view.build_masks());
            let slot = store.mapping.read();
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, mapping))
            {
                *cache.lock() = Some((delta.revision, Arc::clone(&masks)));
            }
            masks
        };
        Ok(view)
    }

    pub(crate) fn new_uncached(
        store: &'a MappedIndexStore,
        mapping: &'a Arc<ReadOnlyFileMapping>,
        delta: &'a DeltaOverlay,
    ) -> io::Result<Self> {
        let bytes = mapping.as_bytes();
        if !verify_header_matches(bytes, &store.layout) {
            return Err(invalid_data(
                "mapped base header does not match expected layout",
            ));
        }
        let pool = bytes
            .get(store.layout.pool_range())
            .ok_or_else(|| invalid_data("mapped pool out of bounds"))?;
        Ok(Self {
            bytes,
            pool,
            layout: store.layout,
            tombstones: delta.tombstones.as_slice(),
            removed_prefixes: delta.removed_dir_prefixes.as_slice(),
            removed_exact_paths: &delta.removed_exact_paths,
            dedup_apps: delta.overlay_store.apps_slice(),
            store_ref: store,
            mapping,
            delta_revision: delta.revision,
            masks: Arc::default(),
        })
    }

    fn build_masks(&self) -> OverlayMasks {
        let mut masks = OverlayMasks::default();
        let mut exact_by_key =
            Self::mask_names_by_parent(self.removed_exact_paths, &mut masks.exact_files);
        let mut prefix_by_key =
            Self::mask_names_by_parent(self.removed_prefixes, &mut masks.prefix_entries);
        if !self.removed_prefixes.is_empty() {
            masks.masked_dirs.resize(self.layout.dirs_count, false);
        }
        if !masks.masked_dirs.is_empty() || !exact_by_key.is_empty() {
            self.visit_directory_keys(&mut |key, id| {
                if let Some(names) = exact_by_key.remove(key) {
                    masks.exact_files.insert(id, names);
                }
                if !masks.masked_dirs.is_empty() {
                    let dir = self
                        .dir_node(id as usize)
                        .expect("visited directory exists");
                    let parent_masked = masks
                        .masked_dirs
                        .get(dir.parent as usize)
                        .copied()
                        .unwrap_or(false);
                    if parent_masked
                        || crate::search::is_removed_prefix_match(key, self.removed_prefixes)
                    {
                        masks.masked_dirs[id as usize] = true;
                        if dir.parent == NO_PARENT {
                            masks
                                .prefix_entries
                                .entry(NO_PARENT)
                                .or_default()
                                .push(key.to_owned());
                        }
                    }
                }
                if let Some(names) = prefix_by_key.remove(key) {
                    masks.prefix_entries.insert(id, names);
                }
                !masks.masked_dirs.is_empty() || !exact_by_key.is_empty()
            });
        }
        masks
    }

    fn mask_names_by_parent<'p>(
        paths: impl IntoIterator<Item = &'p String>,
        root_names: &mut HashMap<u32, Vec<String>>,
    ) -> HashMap<String, Vec<String>> {
        let mut by_key: HashMap<String, Vec<String>> = HashMap::new();
        for path in paths {
            let (parent, name) = parent_and_name(path);
            if parent.is_empty() {
                root_names
                    .entry(NO_PARENT)
                    .or_default()
                    .push(name.to_owned());
            } else {
                by_key
                    .entry(parent.to_owned())
                    .or_default()
                    .push(name.to_owned());
            }
        }
        by_key
    }

    /// Counts directory shadows off the query and UI threads.
    pub(crate) fn prefix_masked_counts(&self) -> (usize, usize) {
        let masks = self.build_masks();
        let dirs = masks.masked_dirs.iter().filter(|&&masked| masked).count();
        let mut files = 0;
        for idx in 0..self.layout.files_count {
            let Some(node) = self.file_node(idx) else {
                continue;
            };
            if node.is_dir() {
                continue;
            }
            let name = self.pool_str(node.name_off, node.name_len);
            if masks
                .masked_dirs
                .get(node.parent as usize)
                .copied()
                .unwrap_or(false)
                || Self::matches_mask_name(&masks.prefix_entries, node.parent, name)
            {
                files += 1;
            }
        }
        (files, dirs)
    }

    fn matches_mask_name(masks: &HashMap<u32, Vec<String>>, parent: u32, name: &str) -> bool {
        masks.get(&parent).is_some_and(|names| {
            if parent == NO_PARENT && (name.contains('/') || name.contains('\\')) {
                let key = normalize_dir_key(name);
                names.contains(&key)
            } else {
                names.iter().any(|key| name_matches(name, key))
            }
        })
    }

    fn collect_target_dirs(&self, target_parents: &HashSet<String>) -> HashMap<String, u32> {
        let mut found = HashMap::with_capacity(target_parents.len());
        if !target_parents.is_empty() {
            self.visit_directory_keys(&mut |key, id| {
                if target_parents.contains(key) {
                    found.entry(key.to_owned()).or_insert(id);
                }
                found.len() < target_parents.len()
            });
        }
        found
    }

    fn resolve_paths<T: Copy + Send + Sync>(
        &self,
        paths: impl IntoIterator<Item = (String, T)>,
        merge: impl Fn(&mut T, T),
    ) -> HashMap<usize, T> {
        let paths: Vec<_> = paths.into_iter().collect();
        let parents = paths
            .iter()
            .map(|(path, _)| parent_and_name(path).0)
            .filter(|parent| !parent.is_empty())
            .map(str::to_owned)
            .collect();
        let ids = self.collect_target_dirs(&parents);
        let mut by_parent: HashMap<u32, HashMap<&str, T>> = HashMap::new();
        for (path, value) in &paths {
            let (parent, name) = parent_and_name(path);
            let id = if parent.is_empty() {
                Some(NO_PARENT)
            } else {
                ids.get(parent).copied()
            };
            if let Some(id) = id {
                by_parent
                    .entry(id)
                    .or_default()
                    .entry(name)
                    .and_modify(|old| merge(old, *value))
                    .or_insert(*value);
            }
        }
        if by_parent.is_empty() {
            return HashMap::new();
        }
        SEARCH_RAYON_POOL.install(|| {
            (0..self.layout.files_count)
                .into_par_iter()
                .filter_map(|idx| {
                    // Resolve immutable slots so cached results remain valid across delta revisions.
                    let node = self.base_file_node(idx)?;
                    let names = by_parent.get(&node.parent)?;
                    let name = self.pool_str(node.name_off, node.name_len);
                    let value = names
                        .get(name)
                        .or_else(|| names.get(name.to_lowercase().as_str()))?;
                    Some((idx, *value))
                })
                .collect()
        })
    }

    fn cached_lookup<T>(
        &self,
        cache: &LookupCache<T>,
        fingerprint: u64,
        len: usize,
        resolve: impl FnOnce() -> T,
    ) -> Arc<T> {
        if let Some((_, _, value)) = cache
            .lock()
            .as_ref()
            .filter(|(hash, count, _)| *hash == fingerprint && *count == len)
        {
            return Arc::clone(value);
        }
        let value = Arc::new(resolve());
        let slot = self.store_ref.mapping.read();
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, self.mapping))
        {
            *cache.lock() = Some((fingerprint, len, Arc::clone(&value)));
        }
        value
    }

    fn is_tombstoned(&self, idx: usize) -> bool {
        self.tombstones
            .get(idx / 64)
            .is_some_and(|w| (w & (1u64 << (idx % 64))) != 0)
    }

    fn recent_ts(&self, idx: usize) -> Option<i64> {
        if self.layout.recent_count == 0 || idx >= self.layout.files_count {
            return None;
        }
        let target = u32::try_from(idx).ok()?;
        let recent_base = self.layout.recent_off;
        let mut lo = 0usize;
        let mut hi = self.layout.recent_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let base = recent_base + mid * MAPPED_RECENT_BYTES;
            let rec = self.bytes.get(base..base + MAPPED_RECENT_BYTES)?;
            let fidx = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]);
            if fidx < target {
                lo = mid + 1;
            } else if fidx > target {
                hi = mid;
            } else {
                let ts_bytes: [u8; 8] = rec[8..16].try_into().ok()?;
                return Some(i64::from_le_bytes(ts_bytes));
            }
        }
        None
    }

    fn base_file_node(&self, idx: usize) -> Option<FileNode> {
        if idx >= self.layout.files_count {
            return None;
        }
        let base = self.layout.files_off + idx * MAPPED_FILE_NODE_BYTES;
        let rec = self.bytes.get(base..base + MAPPED_FILE_NODE_BYTES)?;
        Some(decode_mapped_file(rec))
    }
}

fn parent_and_name(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((parent, name))
            if parent.is_empty() || (parent.len() == 2 && parent.ends_with(':')) =>
        {
            (&path[..=parent.len()], name)
        }
        Some(parts) => parts,
        None => ("", path),
    }
}

fn name_matches(name: &str, key: &str) -> bool {
    name.eq_ignore_ascii_case(key) || (!name.is_ascii() && name.to_lowercase() == key)
}

impl SearchSource for MappedBaseView<'_> {
    fn source_files_len(&self) -> usize {
        self.layout.files_count
    }

    fn file_node(&self, idx: usize) -> Option<FileNode> {
        if self.is_tombstoned(idx) {
            return None;
        }
        self.base_file_node(idx)
    }

    fn pool_str(&self, off: u32, len: u16) -> &str {
        mapped_pool_str(self.pool, off, len)
    }

    fn dirs_len(&self) -> usize {
        self.layout.dirs_count
    }

    fn dir_node(&self, idx: usize) -> Option<DirNode> {
        mapped_dir_node(self.bytes, &self.layout, idx)
    }

    fn visit_directory_keys(&self, f: &mut dyn FnMut(&str, u32) -> bool) -> bool {
        let mut norm = String::new();
        visit_mapped_directory_paths(self.bytes, &self.layout, self.pool, |path, id| {
            write_normalized_key_into(path, &mut norm);
            f(&norm, id)
        })
    }

    fn modified_ts(&self, idx: usize) -> i64 {
        self.recent_ts(idx).unwrap_or(0)
    }

    fn created_ts(&self, idx: usize) -> Option<u64> {
        self.recent_ts(idx)
            .and_then(|ts| u64::try_from(ts).ok())
            .filter(|ts| *ts > 0)
    }

    fn size_bytes(&self, _idx: usize) -> u64 {
        0
    }

    fn has_file_lookup(&self) -> bool {
        false
    }

    fn materialize_path(&self, parent: u32, name: &str) -> String {
        if parent == NO_PARENT {
            return name.to_owned();
        }
        match mapped_materialize_dir(self.bytes, &self.layout, parent) {
            Ok(Some(dir_path)) if !dir_path.is_empty() => {
                let mut out = String::with_capacity(dir_path.len() + 1 + name.len());
                out.push_str(&dir_path);
                append_segment(&mut out, name);
                out
            }
            _ => name.to_owned(),
        }
    }

    fn materialize_entry(&self, idx: usize) -> FileEntry {
        let node = self.file_node(idx).unwrap_or(FileNode {
            search_letters: 0,
            parent: NO_PARENT,
            name_off: 0,
            name_len: 0,
            flags_cat: 0,
        });
        let name = self.pool_str(node.name_off, node.name_len).to_owned();
        let is_dir = node.is_dir();
        let ext = if is_dir {
            String::new()
        } else {
            crate::arena::file_ext(&name).to_owned()
        };
        let parent_dir = if node.parent == NO_PARENT {
            String::new()
        } else {
            mapped_materialize_dir(self.bytes, &self.layout, node.parent)
                .ok()
                .flatten()
                .unwrap_or_default()
        };
        let mut path = String::with_capacity(parent_dir.len() + name.len() + 1);
        if node.parent == NO_PARENT {
            path.push_str(&name);
        } else {
            path.push_str(&parent_dir);
            append_segment(&mut path, &name);
        }
        FileEntry {
            id: (idx as u64) + 1,
            name,
            path,
            parent_dir,
            extension: ext,
            category: node.category(),
            size_bytes: self.size_bytes(idx),
            modified_ts: self.modified_ts(idx),
            is_dir,
            is_hidden: node.is_hidden(),
            is_system: node.is_system(),
        }
    }

    fn apps_slice(&self) -> &[crate::LauncherApp] {
        &[]
    }

    fn dedup_apps_slice(&self) -> &[crate::LauncherApp] {
        self.dedup_apps
    }

    fn dir_id_by_path(&self, normalized_key: &str) -> Option<u32> {
        if normalized_key.is_empty() {
            return None;
        }
        let norm;
        let k = if normalized_key.contains('\\') {
            norm = normalize_dir_key(normalized_key);
            norm.as_str()
        } else {
            normalized_key
        };
        let mut id = None;
        self.visit_directory_keys(&mut |key, candidate| {
            if key == k || (k.len() == 2 && k.ends_with(':') && key.strip_suffix('/') == Some(k)) {
                id = Some(candidate);
                return false;
            }
            true
        });
        id
    }

    fn find_file_index(&self, parent: u32, name: &str, is_dir: bool) -> Option<usize> {
        for idx in 0..self.layout.files_count {
            let Some(node) = self.file_node(idx) else {
                continue;
            };
            if node.parent == parent && node.is_dir() == is_dir {
                let seg = self.pool_str(node.name_off, node.name_len);
                if seg.eq_ignore_ascii_case(name) {
                    return Some(idx);
                }
            }
        }
        None
    }

    fn refinement_cache_key(&self) -> Option<(u64, u64)> {
        Some((self.store_ref.store_id, self.delta_revision))
    }

    fn resolve_indexed_app_files(
        &self,
        catalog_paths: &HashSet<String>,
    ) -> Option<Arc<HashSet<usize>>> {
        let paths = || {
            catalog_paths.iter().map(String::as_str).chain(
                self.dedup_apps
                    .iter()
                    .filter_map(|app| app.file().map(|file| file.path.as_str())),
            )
        };
        let (fingerprint, len) = lookup_fingerprint(paths());
        Some(
            self.cached_lookup(&self.store_ref.app_files_cache, fingerprint, len, || {
                self.resolve_paths(
                    paths().map(|path| (normalize_dir_key(path), ())),
                    |_, ()| {},
                )
                .into_keys()
                .collect()
            }),
        )
    }

    fn resolve_indexed_boosts(
        &self,
        mru_boost: &HashMap<String, i64>,
    ) -> Option<Arc<HashMap<usize, i64>>> {
        let (fingerprint, len) = lookup_fingerprint(mru_boost.iter());
        Some(
            self.cached_lookup(&self.store_ref.mru_boost_cache, fingerprint, len, || {
                self.resolve_paths(
                    mru_boost
                        .iter()
                        .filter(|&(_, &boost)| boost != 0)
                        .map(|(path, &boost)| (normalize_dir_key(path), boost)),
                    |old, boost| *old = (*old).max(boost),
                )
            }),
        )
    }

    fn is_file_overlay_masked(&self, parent: u32, name: &str) -> bool {
        self.masks
            .masked_dirs
            .get(parent as usize)
            .copied()
            .unwrap_or(false)
            || Self::matches_mask_name(&self.masks.exact_files, parent, name)
            || Self::matches_mask_name(&self.masks.prefix_entries, parent, name)
    }

    fn has_overlay_masks(&self) -> bool {
        !self.removed_prefixes.is_empty() || !self.removed_exact_paths.is_empty()
    }

    fn is_overlay_masked(&self, normalized_key: &str) -> bool {
        self.removed_exact_paths.contains(normalized_key)
            || crate::search::is_removed_prefix_match(normalized_key, self.removed_prefixes)
    }
}

fn lookup_fingerprint(entries: impl IntoIterator<Item = impl Hash>) -> (u64, usize) {
    entries.into_iter().fold((0u64, 0), |(hash, len), entry| {
        let mut hasher = DefaultHasher::new();
        entry.hash(&mut hasher);
        (hash.wrapping_add(hasher.finish().rotate_left(23)), len + 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchSource;
    use std::collections::BTreeSet;

    const TEST_EXCL_HASH: u64 = 0x1122_3344_5566_7788;

    fn test_entry(path: &Path, modified_ts: i64) -> FileEntry {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let parent_dir = path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = path
            .extension()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        FileEntry {
            id: 0,
            category: FileCategory::from_extension(&ext, false),
            name,
            path: path.to_string_lossy().into_owned(),
            parent_dir,
            extension: ext,
            size_bytes: 128,
            modified_ts,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    /// Builds a multi-level v5 fixture with Chinese/pinyin names, recent and >14d-old files.
    fn build_fixture(mmap_dir: &Path, generation_no: u64, root: &Path) -> MappedIndexStore {
        let now_ts: i64 = 1_800_000_000;
        let mut builder =
            StreamingV5Builder::new(mmap_dir, generation_no, now_ts, TEST_EXCL_HASH).unwrap();
        assert_eq!(builder.generation(), generation_no);
        builder.set_metadata(
            &[root.to_path_buf()],
            &["vol-guid:0001".into()],
            &["explicit-key".into()],
        );

        let entries = [
            test_entry(&root.join("alpha_plain.txt"), now_ts - 100),
            test_entry(
                &root.join("docs").join("nested").join("deep_alpha_doc.md"),
                now_ts - 200,
            ),
            test_entry(&root.join("中文目录").join("季度报告.txt"), now_ts - 3600),
            test_entry(
                &root.join("拼音目录").join("jidu-huibao-alpha.txt"),
                now_ts - 7200,
            ),
            test_entry(
                &root.join("recent_created.txt"),
                now_ts - MAPPED_RECENT_WINDOW_SECS - 100,
            ),
            test_entry(&root.join("old_archive.txt"), now_ts - 40 * 86_400),
        ];
        // recent_created.txt has an old modified_ts but a recent created_ts: tests max(mod, created).
        let recent_created_ts = (now_ts - 1800) as u64;
        for (i, entry) in entries.iter().enumerate() {
            let created = if i == 4 {
                Some(recent_created_ts)
            } else {
                Some(entry.modified_ts as u64)
            };
            builder.push_entry(entry, created).unwrap();
        }
        builder.finish().expect("finish v5 builder")
    }

    fn file_entries_via_view(store: &MappedIndexStore) -> Vec<(String, i64)> {
        let mapping = store.ensure_mapped().unwrap();
        let delta = DeltaOverlay::new();
        let view = MappedBaseView::new(store, &mapping, &delta).unwrap();
        let mut out = Vec::new();
        for idx in 0..view.source_files_len() {
            let e = view.materialize_entry(idx);
            if !e.is_dir {
                out.push((e.path, view.modified_ts(idx)));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[test]
    fn mapped_search_caches_reuse_lookup_results_and_release_on_unmap() {
        use crate::SearchEngine;
        use std::sync::atomic::AtomicU64;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let store = build_fixture(&tmp.path().join("cache"), 1, &root);
        let mapping = store.ensure_mapped().unwrap();
        let delta = DeltaOverlay::new();
        let view = MappedBaseView::new(&store, &mapping, &delta).unwrap();
        assert!(view.refinement_cache_key().is_some());

        let alpha = normalize_dir_key(&root.join("alpha_plain.txt").to_string_lossy());
        let catalog = HashSet::from([alpha.clone()]);
        let app_slots = view.resolve_indexed_app_files(&catalog).unwrap();
        assert_eq!(app_slots.len(), 1);
        let slot = *app_slots.iter().next().unwrap();
        assert_eq!(view.materialize_entry(slot).name, "alpha_plain.txt");
        assert!(Arc::ptr_eq(
            &app_slots,
            &view.resolve_indexed_app_files(&catalog).unwrap()
        ));
        let boosts = HashMap::from([(alpha, 1_000_000)]);
        let indexed_boosts = view.resolve_indexed_boosts(&boosts).unwrap();
        assert_eq!(indexed_boosts.get(&slot), Some(&1_000_000));
        assert!(Arc::ptr_eq(
            &indexed_boosts,
            &view.resolve_indexed_boosts(&boosts).unwrap()
        ));

        let generation = AtomicU64::new(1);
        let search = |engine: &SearchEngine, query: &str| {
            let (hits, counts) = engine
                .search_with_scores_source(
                    &view,
                    query,
                    FileCategory::All,
                    100,
                    &boosts,
                    &generation,
                    1,
                )
                .unwrap();
            (
                hits.into_iter()
                    .map(|(item, score)| (item.title, score))
                    .collect::<Vec<_>>(),
                counts,
            )
        };
        let engine = SearchEngine::new();
        assert!(!search(&engine, "al").0.is_empty());
        let refined = search(&engine, "alpha");
        assert_eq!(refined.0[0].0, "alpha_plain.txt");
        assert_eq!(refined, search(&SearchEngine::new(), "alpha"));
        drop(view);
        drop(mapping);
        store.unmap();
        assert!(!store.is_mapped());
        assert!(store.app_files_cache.lock().is_none());
        assert!(store.mru_boost_cache.lock().is_none());
    }

    #[test]
    fn mapped_file_masks_apply_to_plain_empty_and_advanced_search() {
        use crate::SearchEngine;
        use std::sync::atomic::AtomicU64;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let store = build_fixture(&tmp.path().join("cache"), 1, &root);
        let mapping = store.ensure_mapped().unwrap();
        let mut delta = DeltaOverlay::new();
        delta.shadow_base_path(&root.join("docs"));
        delta.shadow_base_file(&root.join("alpha_plain.txt"));
        delta.record_changes(2);
        let view = MappedBaseView::new(&store, &mapping, &delta).unwrap();
        let unmasked_delta = DeltaOverlay::new();
        let unmasked = MappedBaseView::new(&store, &mapping, &unmasked_delta).unwrap();
        assert_ne!(view.refinement_cache_key(), unmasked.refinement_cache_key());
        for (parent, name, expected) in [
            (root.clone(), "ALPHA_PLAIN.txt", true),
            (root.join("docs").join("nested"), "deep_alpha_doc.md", true),
            (root.join("拼音目录"), "jidu-huibao-alpha.txt", false),
        ] {
            let parent = view
                .dir_id_by_path(&normalize_dir_key(&parent.to_string_lossy()))
                .unwrap();
            assert_eq!(
                view.is_file_overlay_masked(parent, name),
                expected,
                "{name}"
            );
        }
        let generation = AtomicU64::new(1);
        let engine = SearchEngine::new();
        let request = crate::ranked_page::RankedPageRequest {
            query: String::new(),
            category: FileCategory::Document,
            page_size: 1,
            context: Default::default(),
            session_id: 1,
            cursor: None,
        };
        for (source, expected) in [(&view, 4), (&unmasked, 6)] {
            let page = engine
                .search_ranked_page_in_source(source, &request, &Default::default(), &generation, 1)
                .unwrap();
            assert_eq!(page.counts.document, expected);
            assert_eq!(page.items.len(), 1);
            assert!(page.has_more);
        }
        let boosts = [
            "alpha_plain.txt",
            "docs/nested/deep_alpha_doc.md",
            "拼音目录/jidu-huibao-alpha.txt",
        ]
        .into_iter()
        .map(|path| (normalize_dir_key(&root.join(path).to_string_lossy()), 1_000))
        .collect();
        for query in ["alpha", "", "ext:txt alpha"] {
            let run = |source: &MappedBaseView<'_>| {
                engine
                    .search_with_scores_source(
                        source,
                        query,
                        FileCategory::All,
                        100,
                        &boosts,
                        &generation,
                        1,
                    )
                    .unwrap()
                    .0
                    .into_iter()
                    .map(|(item, _)| item.title)
                    .collect::<Vec<_>>()
            };
            let masked = run(&view);
            let original = run(&unmasked);
            assert!(
                original.iter().any(|title| title == "alpha_plain.txt"),
                "{query:?}"
            );
            assert!(
                !masked
                    .iter()
                    .any(|title| title == "alpha_plain.txt" || title == "deep_alpha_doc.md"),
                "{query:?}: {masked:?}"
            );
            assert!(
                masked.iter().any(|title| title == "jidu-huibao-alpha.txt"),
                "{query:?}"
            );
        }
        assert!(store.overlay_masks_cache.lock().is_some());
        drop(view);
        drop(unmasked);
        drop(mapping);
        store.unmap();
        assert!(store.overlay_masks_cache.lock().is_none());
    }

    #[test]
    fn streaming_v5_builder_produces_generation_cleans_staging_and_stores_levels() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mmap_dir = tmp.path().join("mmap-cache");
        let root = tmp.path().join("data-root");
        let store = build_fixture(&mmap_dir, 7, &root);

        assert_eq!(store.file_path, mmap_dir.join("index-7.v5"));
        assert!(store.file_path.is_file(), "index-7.v5 must be written");
        assert_eq!(
            store.file_count, 6,
            "regular file count excludes directories"
        );
        assert_eq!(store.exclusion_hash, TEST_EXCL_HASH);
        assert_eq!(store.saved_at_ts, 1_800_000_000);
        assert_eq!(store.roots, vec![root.clone()]);
        assert!(store.dir_count > 4, "multi-level directories recorded");
        assert!(store.is_mapped(), "freshly opened store is mapped");

        // No .part files or .v5-build-* staging directories may remain.
        for entry in fs::read_dir(&mmap_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                name == "index-7.v5",
                "unexpected leftover artifact in mmap dir: {name}"
            );
        }

        // Multi-level + Chinese/pinyin names materialize accurately and recent window is right.
        let entries = file_entries_via_view(&store);
        let paths: BTreeSet<&str> = entries.iter().map(|(p, _)| p.as_str()).collect();
        for suffix in [
            "alpha_plain.txt",
            "deep_alpha_doc.md",
            "季度报告.txt",
            "jidu-huibao-alpha.txt",
            "recent_created.txt",
            "old_archive.txt",
        ] {
            assert!(
                paths.iter().any(|p| p.ends_with(suffix)),
                "expected file ending {suffix} in {paths:?}"
            );
        }
        let recent_ts_of = |needle: &str| {
            entries
                .iter()
                .find(|(p, _)| p.ends_with(needle))
                .map(|(_, ts)| *ts)
                .unwrap()
        };
        assert_eq!(recent_ts_of("季度报告.txt"), 1_800_000_000 - 3600);
        assert_eq!(recent_ts_of("recent_created.txt"), 1_800_000_000 - 1800);
        assert_eq!(
            recent_ts_of("old_archive.txt"),
            0,
            ">14d-old file is absent from sparse recent activity table"
        );
        assert_eq!(recent_ts_of("alpha_plain.txt"), 1_800_000_000 - 100);

        // Directory key lookup works for nested Chinese directories.
        let dir_map = store.dir_key_map().expect("dir key map while mapped");
        let expected_nested = normalize_dir_key(&root.join("中文目录").to_string_lossy());
        assert!(dir_map.contains_key(&expected_nested));
    }

    #[test]
    fn mapped_store_remap_after_unmap_preserves_data_and_matching_loader_works() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mmap_dir = tmp.path().join("mmap-cache");
        let root = tmp.path().join("root");
        let store = build_fixture(&mmap_dir, 11, &root);

        let before = file_entries_via_view(&store);
        let raw_before = fs::read(&store.file_path).unwrap();
        assert!(raw_before.len() > V5_HEADER_LEN);

        store.unmap();
        assert!(!store.is_mapped());
        store.unmap();
        assert!(!store.is_mapped(), "unmap is idempotent");
        // Mapped materialization requires mapping — ensure_mapped remaps on demand.
        let fresh = store.ensure_mapped().expect("ensure_mapped remaps");
        assert!(store.is_mapped());
        assert_eq!(
            fresh.as_bytes(),
            &raw_before[..],
            "remapped bytes identical"
        );
        drop(fresh);
        assert_eq!(
            file_entries_via_view(&store),
            before,
            "entries identical after remap"
        );

        // open_latest_matching respects exclusion hash, roots and volume keys.
        let reopened = MappedIndexStore::open_latest_matching(
            &mmap_dir,
            TEST_EXCL_HASH,
            std::slice::from_ref(&root),
            &["vol-guid:0001".into()],
        )
        .unwrap()
        .expect("matching generation loads");
        assert_eq!(reopened.file_path, store.file_path);

        let wrong_hash = MappedIndexStore::open_latest_matching(
            &mmap_dir,
            TEST_EXCL_HASH ^ 1,
            std::slice::from_ref(&root),
            &[],
        )
        .unwrap();
        assert!(
            wrong_hash.is_none(),
            "mismatched exclusion hash must be rejected"
        );

        let wrong_roots = MappedIndexStore::open_latest_matching(
            &mmap_dir,
            TEST_EXCL_HASH,
            &[PathBuf::from(r"D:\completely-other-root")],
            &[],
        )
        .unwrap();
        assert!(wrong_roots.is_none(), "mismatched roots must be rejected");
    }

    fn recompute_content_hash(bytes: &mut [u8]) {
        let meta_off = read_u64(bytes, H_META_OFF).unwrap() as usize;
        let meta_len = read_u64(bytes, H_META_LEN).unwrap() as usize;
        let pool_off = read_u64(bytes, H_POOL_OFF).unwrap() as usize;
        let pool_len = read_u64(bytes, H_POOL_LEN).unwrap() as usize;
        let dirs_off = read_u64(bytes, H_DIRS_OFF).unwrap() as usize;
        let dirs_count = read_u64(bytes, H_DIRS_COUNT).unwrap() as usize;
        let files_off = read_u64(bytes, H_FILES_OFF).unwrap() as usize;
        let files_count = read_u64(bytes, H_FILES_COUNT).unwrap() as usize;
        let recent_off = read_u64(bytes, H_RECENT_OFF).unwrap() as usize;
        let recent_count = read_u64(bytes, H_RECENT_COUNT).unwrap() as usize;

        let meta = bytes[meta_off..meta_off + meta_len].to_vec();
        let pool = bytes[pool_off..pool_off + pool_len].to_vec();
        let dirs = bytes[dirs_off..dirs_off + dirs_count * MAPPED_DIR_NODE_BYTES].to_vec();
        let files = bytes[files_off..files_off + files_count * MAPPED_FILE_NODE_BYTES].to_vec();
        let recent = bytes[recent_off..recent_off + recent_count * MAPPED_RECENT_BYTES].to_vec();
        let hash = compute_content_hash(&meta, &pool, &dirs, &files, &recent);
        write_u64_le(bytes, H_CONTENT_HASH, hash);
    }

    fn assert_open_err_never_panics(dir: &Path, label: &str, bytes: Vec<u8>) {
        let path = dir.join(format!("corrupt-{label}.v5"));
        fs::write(&path, bytes).unwrap();
        let outcome = std::panic::catch_unwind(|| MappedIndexStore::open(&path));
        match outcome {
            Ok(Ok(_)) => panic!("corrupt v5 ({label}) unexpectedly opened Ok"),
            Ok(Err(_)) => {}
            Err(panic_payload) => {
                std::panic::resume_unwind(panic_payload);
            }
        }
    }

    #[test]
    fn mapped_store_open_rejects_magic_version_checksum_truncation_and_bad_offsets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mmap_dir = tmp.path().join("mmap-cache");
        let root = tmp.path().join("root");
        let store = build_fixture(&mmap_dir, 3, &root);
        drop(store);

        let raw = fs::read(mmap_dir.join("index-3.v5")).unwrap();
        assert!(MappedIndexStore::open(mmap_dir.join("missing.v5")).is_err());

        // Magic tamper.
        let mut bad_magic = raw.clone();
        bad_magic[0] ^= 0xFF;
        assert_open_err_never_panics(&mmap_dir, "magic", bad_magic);

        // Version tamper (both older and newer).
        for version in [0u32, 4, 6, 9999] {
            let mut bad_ver = raw.clone();
            write_u32_le(&mut bad_ver, H_VERSION, version);
            assert_open_err_never_panics(&mmap_dir, &format!("ver-{version}"), bad_ver);
        }

        // Arbitrary byte flips across sections without recomputing hash → checksum error.
        let files_off = read_u64(&raw, H_FILES_OFF).unwrap() as usize;
        let pool_off = read_u64(&raw, H_POOL_OFF).unwrap() as usize;
        for (label, offset) in [
            ("pool-byte", pool_off + 1),
            ("file-flags-byte", files_off + 14),
            (
                "recent-byte",
                read_u64(&raw, H_RECENT_OFF).unwrap() as usize + 8,
            ),
        ] {
            let mut flipped = raw.clone();
            flipped[offset] ^= 0x55;
            assert_open_err_never_panics(&mmap_dir, label, flipped);
        }

        // Truncations at many boundaries.
        for (i, len) in [
            0usize,
            1,
            V5_HEADER_LEN - 1,
            V5_HEADER_LEN,
            raw.len() / 2,
            raw.len() - 1,
        ]
        .into_iter()
        .enumerate()
        {
            assert_open_err_never_panics(&mmap_dir, &format!("trunc-{i}"), raw[..len].to_vec());
        }

        // Forged out-of-bounds name_off / parent WITH valid checksum recomputed so
        // per-record validators themselves must reject them.
        let dirs_off = read_u64(&raw, H_DIRS_OFF).unwrap() as usize;
        let dirs_count = read_u64(&raw, H_DIRS_COUNT).unwrap() as usize;
        assert!(dirs_count >= 2);

        let mut file_bad_name_off = raw.clone();
        write_u32_le(&mut file_bad_name_off, files_off + 8, u32::MAX - 10);
        recompute_content_hash(&mut file_bad_name_off);
        assert_open_err_never_panics(&mmap_dir, "file-name-off-oob", file_bad_name_off);

        let mut file_bad_parent = raw.clone();
        write_u32_le(
            &mut file_bad_parent,
            files_off + 4,
            u32::try_from(dirs_count + 50).unwrap(),
        );
        recompute_content_hash(&mut file_bad_parent);
        assert_open_err_never_panics(&mmap_dir, "file-parent-oob", file_bad_parent);

        let mut dir_bad_name_off = raw.clone();
        write_u32_le(&mut dir_bad_name_off, dirs_off + 4, u32::MAX - 5);
        recompute_content_hash(&mut dir_bad_name_off);
        assert_open_err_never_panics(&mmap_dir, "dir-name-off-oob", dir_bad_name_off);

        let mut dir_bad_parent = raw.clone();
        write_u32_le(
            &mut dir_bad_parent,
            dirs_off,
            u32::try_from(dirs_count + 50).unwrap(),
        );
        recompute_content_hash(&mut dir_bad_parent);
        assert_open_err_never_panics(&mmap_dir, "dir-parent-oob", dir_bad_parent);

        // Self-referential directory parent must also be rejected.
        let mut dir_self_parent = raw.clone();
        write_u32_le(&mut dir_self_parent, dirs_off, 0u32);
        recompute_content_hash(&mut dir_self_parent);
        assert_open_err_never_panics(&mmap_dir, "dir-self-parent", dir_self_parent);

        // Offsets section overflows / unaligned header offsets.
        let mut bad_align = raw.clone();
        write_u64_le(&mut bad_align, H_POOL_OFF, 121);
        assert_open_err_never_panics(&mmap_dir, "unaligned-pool-off", bad_align);
    }
}
