//! Compact parent-id arena storing indexed directories, files, and app entries.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::io::{self, Read, Write};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use nianova_ext_sdk::{FileCategory, FileEntry, NianovaError, Result};
use serde::{Deserialize, Serialize};

use crate::exclusion::{ExclusionMatcher, normalize_dir_key, normalize_path_for_match};
use crate::snapshot::{
    DIR_RECORD_BYTES, FILE_FIXED_BYTES, FILE_META_BYTES, LimitedReader, LimitedWriter,
    MAX_SNAPSHOT_BYTES, SPARSE_RECORD_BYTES, V4HeaderInfo, category_from_u8, category_to_u8,
    invalid_data_io_error, limit_exceeded_io_error, read_arr, write_v4_header,
};

/// Sentinel parent ID indicating a root directory node.
pub const NO_PARENT: u32 = u32::MAX;

/// Entry name contains at least one CJK ideograph.
pub const FLAG_HAS_CJK: u8 = 1 << 0;
/// Entry carries the hidden attribute (or dotfile on Unix).
pub const FLAG_HIDDEN: u8 = 1 << 1;
/// Entry carries the system attribute.
pub const FLAG_SYSTEM: u8 = 1 << 2;
/// Entry represents a directory/folder.
pub const FLAG_IS_DIR: u8 = 1 << 3;

/// Internal alive bit packed into `FileNode::flags_cat` (never exposed via `flags()`).
const FLAG_ALIVE: u8 = 1 << 4;
const CATEGORY_MASK: u16 = 0xF;

/// Process-wide monotonic store identity; never reused across `IndexStore` instances.
static NEXT_STORE_ID: AtomicU64 = AtomicU64::new(1);

/// Active indexing mode displayed in the search footer and settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexMode {
    ServiceConnected,
    FallbackDirIndex,
    Paused,
}

impl IndexMode {
    /// Human-readable Chinese label for UI display.
    pub fn label(&self) -> &'static str {
        match self {
            Self::ServiceConnected => "索引服务模式",
            Self::FallbackDirIndex => "目录索引模式",
            Self::Paused => "已暂停",
        }
    }
}

/// Snapshot of live index status and counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStats {
    pub mode: IndexMode,
    pub file_count: usize,
    pub dir_count: usize,
    pub last_updated_ts: i64,
    pub is_paused: bool,
    pub is_scanning: bool,
    pub app_count: usize,
    pub offline_roots: usize,
}

/// Per-category match counts computed before applying the selected category filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryCounts {
    pub all: usize,
    pub app: usize,
    pub document: usize,
    pub image: usize,
    pub video: usize,
    pub audio: usize,
    pub code: usize,
    pub archive: usize,
    pub folder: usize,
    pub other: usize,
}

impl CategoryCounts {
    /// Returns the count for `category`.
    pub fn get(&self, category: FileCategory) -> usize {
        match category {
            FileCategory::All => self.all,
            FileCategory::App => self.app,
            FileCategory::Document => self.document,
            FileCategory::Image => self.image,
            FileCategory::Video => self.video,
            FileCategory::Audio => self.audio,
            FileCategory::Code => self.code,
            FileCategory::Archive => self.archive,
            FileCategory::Folder => self.folder,
            FileCategory::Other => self.other,
        }
    }

    /// Increments the total count and the bucket corresponding to `category`.
    pub fn inc(&mut self, category: FileCategory) {
        self.all += 1;
        match category {
            FileCategory::All => {}
            FileCategory::App => self.app += 1,
            FileCategory::Document => self.document += 1,
            FileCategory::Image => self.image += 1,
            FileCategory::Video => self.video += 1,
            FileCategory::Audio => self.audio += 1,
            FileCategory::Code => self.code += 1,
            FileCategory::Archive => self.archive += 1,
            FileCategory::Folder => self.folder += 1,
            FileCategory::Other => self.other += 1,
        }
    }

    /// Adds counts from `other` into `self`.
    pub fn merge(&mut self, other: Self) {
        self.all += other.all;
        self.app += other.app;
        self.document += other.document;
        self.image += other.image;
        self.video += other.video;
        self.audio += other.audio;
        self.code += other.code;
        self.archive += other.archive;
        self.folder += other.folder;
        self.other += other.other;
    }
}

/// Compact directory tree node referencing a segment inside [`IndexStore`]'s string pool.
#[derive(Clone, Copy, Debug)]
pub struct DirNode {
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u8,
    pub alive: bool,
}

/// Compact 16-byte file (or folder) entry referencing a segment in the string pool.
/// Cold size/timestamp metadata lives in [`FileMetaTable`] or sparse maps on [`IndexStore`].
#[derive(Clone, Copy, Debug)]
pub struct FileNode {
    /// Necessary ASCII letters for literal, fuzzy and all supported pinyin readings.
    pub(crate) search_letters: u32,
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    /// Low 4 bits store category tag (0..=9), high bits store flags plus internal alive bit.
    pub flags_cat: u16,
}

const _: () = assert!(std::mem::size_of::<FileNode>() == 16);

impl FileNode {
    #[inline]
    pub fn is_alive(&self) -> bool {
        (self.flags_cat & ((FLAG_ALIVE as u16) << 4)) != 0
    }

    #[inline]
    pub fn is_dir(&self) -> bool {
        self.flags() & FLAG_IS_DIR != 0
    }

    #[inline]
    pub fn has_cjk(&self) -> bool {
        self.flags() & FLAG_HAS_CJK != 0
    }

    #[inline]
    pub fn is_hidden(&self) -> bool {
        self.flags() & FLAG_HIDDEN != 0
    }

    #[inline]
    pub fn is_system(&self) -> bool {
        self.flags() & FLAG_SYSTEM != 0
    }

    #[inline]
    pub fn category(&self) -> FileCategory {
        category_from_u8((self.flags_cat & CATEGORY_MASK) as u8).unwrap_or(FileCategory::Other)
    }

    #[inline]
    pub fn flags(&self) -> u8 {
        ((self.flags_cat >> 4) as u8) & !FLAG_ALIVE
    }

    #[inline]
    fn set_alive(&mut self, alive: bool) {
        let bit = (FLAG_ALIVE as u16) << 4;
        if alive {
            self.flags_cat |= bit;
        } else {
            self.flags_cat &= !bit;
        }
    }

    #[inline]
    fn set_flags(&mut self, flags: u8) {
        self.flags_cat = pack_flags_cat(flags, self.category(), self.is_alive());
    }

    #[inline]
    fn set_category(&mut self, category: FileCategory) {
        self.flags_cat =
            (self.flags_cat & !CATEGORY_MASK) | u16::from(category_to_u8(category) & 0xF);
    }
}

#[inline]
pub(crate) fn pack_flags_cat(flags: u8, category: FileCategory, alive: bool) -> u16 {
    let mut f = flags & !FLAG_ALIVE;
    if alive {
        f |= FLAG_ALIVE;
    }
    ((f as u16) << 4) | u16::from(category_to_u8(category) & 0xF)
}

/// Cold per-file metadata stored as `u32` lanes plus sparse overflow tables.
/// Allocated on demand once any entry has non-zero `size_bytes` or `modified_ts`.
struct FileMetaTable {
    size_lo: Vec<u32>,
    modified_lo: Vec<u32>,
    created_lo: Vec<u32>,
    large_sizes: HashMap<u32, u64>,
    overflow_modified: HashMap<u32, i64>,
    overflow_created: HashMap<u32, u64>,
}

impl FileMetaTable {
    fn new_empty(len: usize) -> Self {
        Self {
            size_lo: vec![0; len],
            modified_lo: vec![0; len],
            created_lo: vec![0; len],
            large_sizes: HashMap::new(),
            overflow_modified: HashMap::new(),
            overflow_created: HashMap::new(),
        }
    }

    fn push_default(&mut self) {
        self.size_lo.push(0);
        self.modified_lo.push(0);
        self.created_lo.push(0);
    }

    #[inline]
    fn set_size(&mut self, idx: usize, value: u64) {
        let key = idx as u32;
        if value <= u64::from(u32::MAX) {
            self.size_lo[idx] = value as u32;
            self.large_sizes.remove(&key);
        } else {
            self.size_lo[idx] = u32::MAX;
            self.large_sizes.insert(key, value);
        }
    }

    #[inline]
    fn size(&self, idx: usize) -> u64 {
        let lo = self.size_lo[idx];
        if lo == u32::MAX {
            self.large_sizes
                .get(&(idx as u32))
                .copied()
                .unwrap_or(u64::from(lo))
        } else {
            u64::from(lo)
        }
    }

    #[inline]
    fn set_modified(&mut self, idx: usize, value: i64) {
        let key = idx as u32;
        if (0..i64::from(u32::MAX)).contains(&value) {
            self.modified_lo[idx] = value as u32;
            self.overflow_modified.remove(&key);
        } else {
            self.modified_lo[idx] = u32::MAX;
            self.overflow_modified.insert(key, value);
        }
    }

    #[inline]
    fn modified(&self, idx: usize) -> i64 {
        let lo = self.modified_lo[idx];
        if lo == u32::MAX {
            self.overflow_modified
                .get(&(idx as u32))
                .copied()
                .unwrap_or(i64::from(lo))
        } else {
            i64::from(lo)
        }
    }

    #[inline]
    fn set_created(&mut self, idx: usize, ts: u64) {
        let key = idx as u32;
        if ts == 0 {
            self.created_lo[idx] = 0;
            self.overflow_created.remove(&key);
        } else if ts < u64::from(u32::MAX) {
            self.created_lo[idx] = ts as u32;
            self.overflow_created.remove(&key);
        } else {
            self.created_lo[idx] = u32::MAX;
            self.overflow_created.insert(key, ts);
        }
    }

    #[inline]
    fn created(&self, idx: usize) -> Option<u64> {
        let lo = self.created_lo[idx];
        if lo == 0 {
            None
        } else if lo == u32::MAX {
            self.overflow_created
                .get(&(idx as u32))
                .copied()
                .or(Some(u64::from(lo)))
        } else {
            Some(u64::from(lo))
        }
    }

    fn shrink_to_fit(&mut self) {
        self.size_lo.shrink_to_fit();
        self.modified_lo.shrink_to_fit();
        self.created_lo.shrink_to_fit();
        self.large_sizes.shrink_to_fit();
        self.overflow_modified.shrink_to_fit();
        self.overflow_created.shrink_to_fit();
    }

    fn estimated_bytes(&self) -> usize {
        (self.size_lo.capacity() + self.modified_lo.capacity() + self.created_lo.capacity())
            .saturating_mul(std::mem::size_of::<u32>())
            + self.large_sizes.capacity() * std::mem::size_of::<(u32, u64)>()
            + self.overflow_modified.capacity() * std::mem::size_of::<(u32, i64)>()
            + self.overflow_created.capacity() * std::mem::size_of::<(u32, u64)>()
    }
}

/// Chained hash buckets into the file arena. No duplicate strings or per-file
/// allocations. The caller verifies the name and parent even on hash collisions.
#[derive(Default)]
struct FileLookup {
    hash: RandomState,
    heads: Vec<u32>,
    next: Vec<u32>,
}

impl FileLookup {
    fn bucket(&self, parent: u32, name: &str) -> usize {
        let mut hasher = self.hash.build_hasher();
        parent.hash(&mut hasher);
        if name.is_ascii() {
            // Stream lowercase ASCII bytes directly into the hasher without allocating.
            for byte in name.bytes() {
                hasher.write_u8(byte.to_ascii_lowercase());
            }
        } else {
            for byte in name.to_lowercase().bytes() {
                hasher.write_u8(byte);
            }
        }
        hasher.write_u8(0xff);
        hasher.finish() as usize & (self.heads.len() - 1)
    }

    fn rebuild(&mut self, files: &[FileNode], pool: &str) {
        self.heads = vec![NO_PARENT; files.len().max(16).next_power_of_two()];
        self.next = Vec::with_capacity(files.len());
        for file in files {
            self.push(file, pool);
        }
    }

    fn shrink_to_fit(&mut self) {
        self.heads.shrink_to_fit();
        self.next.shrink_to_fit();
    }

    fn push(&mut self, file: &FileNode, pool: &str) {
        let name = slice_str(pool, file.name_off, file.name_len);
        let bucket = self.bucket(file.parent, name);
        let idx = self.next.len() as u32;
        self.next.push(self.heads[bucket]);
        self.heads[bucket] = idx;
    }

    fn candidates(&self, parent: u32, name: &str) -> impl Iterator<Item = usize> + '_ {
        let mut cur = if self.heads.is_empty() {
            NO_PARENT
        } else {
            self.heads[self.bucket(parent, name)]
        };
        std::iter::from_fn(move || {
            if cur == NO_PARENT {
                return None;
            }
            let idx = cur as usize;
            cur = self.next.get(idx).copied().unwrap_or(NO_PARENT);
            Some(idx)
        })
    }
}

/// Chained `(parent_dir_id, name)` hash lookup over `dirs` using ~8 B per directory
/// and zero heap-allocated path strings.
#[derive(Default)]
struct DirChildLookup {
    hash: RandomState,
    heads: Vec<u32>,
    next: Vec<u32>,
}

impl DirChildLookup {
    fn bucket(&self, parent: u32, name: &str) -> usize {
        let mut hasher = self.hash.build_hasher();
        parent.hash(&mut hasher);
        if name.is_ascii() {
            for byte in name.bytes() {
                let b = if byte == b'\\' {
                    b'/'
                } else {
                    byte.to_ascii_lowercase()
                };
                hasher.write_u8(b);
            }
        } else {
            let lowered = name.replace('\\', "/").to_lowercase();
            hasher.write(lowered.as_bytes());
        }
        hasher.write_u8(0xff);
        hasher.finish() as usize & (self.heads.len() - 1)
    }

    fn link(&mut self, id: u32, dirs: &[DirNode], pool: &str) {
        let dir = &dirs[id as usize];
        let name = slice_str(pool, dir.name_off, dir.name_len);
        let bucket = self.bucket(dir.parent, name);
        self.next[id as usize] = self.heads[bucket];
        self.heads[bucket] = id;
    }

    fn rebuild(&mut self, dirs: &[DirNode], pool: &str) {
        self.heads = vec![NO_PARENT; dirs.len().max(16).next_power_of_two()];
        self.next = vec![NO_PARENT; dirs.len()];
        for id in (0..dirs.len()).rev() {
            self.link(id as u32, dirs, pool);
        }
    }

    fn push(&mut self, id: u32, dirs: &[DirNode], pool: &str) {
        if self.heads.is_empty() || self.next.len() != id as usize {
            self.rebuild(dirs, pool);
            return;
        }
        self.next.push(NO_PARENT);
        self.link(id, dirs, pool);
    }

    fn candidates(&self, parent: u32, name: &str) -> impl Iterator<Item = usize> + '_ {
        let mut cur = if self.heads.is_empty() {
            NO_PARENT
        } else {
            self.heads[self.bucket(parent, name)]
        };
        std::iter::from_fn(move || {
            if cur == NO_PARENT {
                return None;
            }
            let idx = cur as usize;
            cur = self.next.get(idx).copied().unwrap_or(NO_PARENT);
            Some(idx)
        })
    }

    fn find_child(&self, parent: u32, name: &str, dirs: &[DirNode], pool: &str) -> Option<u32> {
        let mut dead_match = None;
        for idx in self.candidates(parent, name) {
            let Some(dir) = dirs.get(idx) else { continue };
            if dir.parent != parent {
                continue;
            }
            if !dir_name_eq(slice_str(pool, dir.name_off, dir.name_len), name) {
                continue;
            }
            if dir.alive {
                return Some(idx as u32);
            }
            if dead_match.is_none() {
                dead_match = Some(idx as u32);
            }
        }
        dead_match
    }

    fn shrink_to_fit(&mut self) {
        self.heads.shrink_to_fit();
        self.next.shrink_to_fit();
    }

    fn estimated_bytes(&self) -> usize {
        (self.heads.capacity() + self.next.capacity()) * std::mem::size_of::<u32>()
    }
}

/// Compact parent-id arena holding indexed directories, files, and launcher apps.
pub struct IndexStore {
    pool: String,
    dirs: Vec<DirNode>,
    files: Vec<FileNode>,
    lookup: Option<FileLookup>,
    maintain_file_lookup: bool,
    id: u64,
    revision: u64,
    dir_lookup: DirChildLookup,
    meta: Option<FileMetaTable>,
    sparse_created: HashMap<u32, u64>,
    nonstandard_dir_names: bool,
    explicit_root_keys: HashSet<String>,
    apps: Vec<crate::LauncherApp>,
    next_id: u64,
    alive_dirs: usize,
    alive_files: usize,
    alive_regular_files: usize,
}

impl Default for IndexStore {
    fn default() -> Self {
        Self::new()
    }
}

impl IndexStore {
    /// Creates an empty index store with `FileLookup` maintained.
    pub fn new() -> Self {
        Self::with_file_lookup(true)
    }

    /// Creates an empty index store for USN-backed volumes without allocating or
    /// maintaining the `(parent, name)` `FileLookup` hash chains. Incremental lookup
    /// is served by `UsnVolumeIndex`'s FRN map plus `remove_file_by_index` instead.
    pub fn new_compact_usn() -> Self {
        Self::with_file_lookup(false)
    }

    fn with_file_lookup(maintain_file_lookup: bool) -> Self {
        Self {
            pool: String::new(),
            dirs: Vec::new(),
            files: Vec::new(),
            lookup: maintain_file_lookup.then(FileLookup::default),
            maintain_file_lookup,
            id: NEXT_STORE_ID.fetch_add(1, AtomicOrdering::Relaxed),
            revision: 1,
            dir_lookup: DirChildLookup::default(),
            meta: None,
            sparse_created: HashMap::new(),
            nonstandard_dir_names: false,
            explicit_root_keys: HashSet::new(),
            apps: Vec::new(),
            next_id: 1,
            alive_dirs: 0,
            alive_files: 0,
            alive_regular_files: 0,
        }
    }

    /// Returns `true` when the `(parent, name)` `FileLookup` is allocated and maintained.
    pub fn has_file_lookup(&self) -> bool {
        self.lookup.is_some()
    }

    /// Releases the `(parent, name)` `FileLookup` hash chains to reclaim idle heap memory.
    ///
    /// Lookups fall back to linear scans over matching parent/name predicates until a
    /// future rebuild allocates the lookup again (`maintain_file_lookup` stays unchanged).
    pub fn drop_file_lookup(&mut self) {
        if self.lookup.take().is_some() {
            self.bump_revision();
        }
    }

    /// Globally unique identity of this store instance (monotonic, never reused).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Monotonically increasing content revision bumped on store mutations.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    #[inline]
    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Removes all directories, files, and apps from the store and releases heap capacity.
    pub fn clear(&mut self) {
        // Replacing with a fresh store drops and frees all existing backing buffers
        // while preserving the store's `FileLookup` maintenance mode.
        *self = Self::with_file_lookup(self.maintain_file_lookup);
    }

    /// Merges alive entries and explicit root keys from `other` (typically a freshly
    /// built per-volume store) into this store, preserving existing apps.
    pub fn absorb_from(&mut self, other: &IndexStore) {
        self.absorb_from_with_remap(other);
    }

    /// Same as [`Self::absorb_from`], returning `other` file index -> `self` file index map
    /// (`u32::MAX` for entries skipped or not alive).
    pub fn absorb_from_with_remap(&mut self, other: &IndexStore) -> Vec<u32> {
        self.bump_revision();
        let mut file_remap = vec![u32::MAX; other.files.len()];
        let mut dir_remap = vec![NO_PARENT; other.dirs.len()];
        for (idx, dir) in other.dirs.iter().enumerate() {
            if !dir.alive {
                continue;
            }
            let parent = if dir.parent == NO_PARENT {
                NO_PARENT
            } else {
                dir_remap
                    .get(dir.parent as usize)
                    .copied()
                    .unwrap_or(NO_PARENT)
            };
            let name = other.pool_str(dir.name_off, dir.name_len);
            let id = self.insert_dir(
                parent,
                name,
                dir.flags & FLAG_HIDDEN != 0,
                dir.flags & FLAG_SYSTEM != 0,
            );
            dir_remap[idx] = id;
        }

        for (src_idx, file) in other.files.iter().enumerate() {
            if !file.is_alive() {
                continue;
            }
            let parent = if file.parent == NO_PARENT {
                NO_PARENT
            } else {
                let Some(&p) = dir_remap.get(file.parent as usize) else {
                    continue;
                };
                p
            };
            if file.parent != NO_PARENT && parent == NO_PARENT {
                continue;
            }
            let name = other.pool_str(file.name_off, file.name_len);
            let category = file.category();
            let is_dir = file.is_dir();
            let is_hidden = file.is_hidden();
            let is_system = file.is_system();
            let size_bytes = other.size_bytes(src_idx);
            let modified_ts = other.modified_ts(src_idx);
            let created = other.created_ts(src_idx);
            let dst_idx = if let Some(idx) = self.revive_file_index(parent, name, is_dir) {
                self.update_file_node(
                    idx,
                    "",
                    category,
                    size_bytes,
                    modified_ts,
                    is_hidden,
                    is_system,
                );
                idx
            } else {
                self.insert_file_returning_index(
                    parent,
                    name,
                    "",
                    category,
                    size_bytes,
                    modified_ts,
                    is_hidden,
                    is_system,
                )
            };
            if created.is_some() {
                self.set_created_ts(dst_idx, created);
            }
            file_remap[src_idx] = u32::try_from(dst_idx).unwrap_or(u32::MAX);
        }

        for key in &other.explicit_root_keys {
            self.explicit_root_keys.insert(key.clone());
        }
        file_remap
    }

    /// Atomically replaces store contents with `fresh`, retaining existing launcher apps.
    pub fn replace_preserving_apps(&mut self, mut fresh: IndexStore) {
        std::mem::swap(&mut self.apps, &mut fresh.apps);
        let max_app_id = fresh
            .apps
            .iter()
            .filter_map(|a| a.file().map(|e| e.id))
            .max()
            .unwrap_or(0);
        fresh.next_id = fresh
            .next_id
            .max(self.next_id)
            .max(max_app_id.saturating_add(1))
            .max(1);
        *self = fresh;
        self.bump_revision();
    }

    /// Shrinks all arena and lookup containers so capacity matches live length.
    pub fn shrink_to_fit(&mut self) {
        self.pool.shrink_to_fit();
        self.dirs.shrink_to_fit();
        self.files.shrink_to_fit();
        if let Some(lookup) = &mut self.lookup {
            lookup.shrink_to_fit();
        }
        self.dir_lookup.shrink_to_fit();
        if let Some(meta) = &mut self.meta {
            meta.shrink_to_fit();
        }
        self.sparse_created.shrink_to_fit();
        self.explicit_root_keys.shrink_to_fit();
        self.apps.shrink_to_fit();
    }

    /// Compacts away tombstoned directories and files, rebuilding the string pool
    /// and lookup tables. Directory file entries reuse `DirNode` name spans.
    pub fn compact_in_place(&mut self) {
        self.compact_in_place_with_remap();
    }

    /// Compacts and returns `old_file_idx -> new_file_idx` (`u32::MAX` for removed slots).
    pub fn compact_in_place_with_remap(&mut self) -> Vec<u32> {
        self.bump_revision();
        let old_files_len = self.files.len();
        let mut remap = vec![u32::MAX; old_files_len];
        let dir_len = self.dirs.len();
        if self.alive_dirs == dir_len && self.alive_files == old_files_len {
            self.shrink_to_fit();
            remap
                .iter_mut()
                .enumerate()
                .for_each(|(i, slot)| *slot = i as u32);
            return remap;
        }

        // 0 = unknown, 1 = visiting, 2 = alive & acyclic parent chain, 3 = dead/unreachable.
        let mut state = vec![0u8; dir_len];
        let mut chain = Vec::new();
        for start in 0..dir_len {
            if state[start] >= 2 {
                continue;
            }
            chain.clear();
            let mut cur = start;
            let valid = loop {
                if cur >= dir_len || !self.dirs[cur].alive {
                    break false;
                }
                match state[cur] {
                    2 => break true,
                    3 | 1 => break false,
                    _ => {
                        state[cur] = 1;
                        chain.push(cur);
                        let parent = self.dirs[cur].parent;
                        if parent == NO_PARENT {
                            break true;
                        }
                        cur = parent as usize;
                    }
                }
            };
            let final_state = if valid { 2 } else { 3 };
            for idx in chain.drain(..) {
                state[idx] = final_state;
            }
        }

        let mut dir_remap = vec![NO_PARENT; dir_len];
        let mut new_pool = String::with_capacity(self.pool.len());
        let mut new_dirs = Vec::with_capacity(self.alive_dirs);
        for (idx, dir) in self.dirs.iter().enumerate() {
            if state[idx] != 2 {
                continue;
            }
            let new_id = new_dirs.len() as u32;
            dir_remap[idx] = new_id;
            let name = slice_str(&self.pool, dir.name_off, dir.name_len);
            let (name_off, name_len) = push_pool_span(&mut new_pool, name);
            new_dirs.push(DirNode {
                parent: NO_PARENT,
                name_off,
                name_len,
                flags: dir.flags,
                alive: true,
            });
        }
        for (idx, dir) in self.dirs.iter().enumerate() {
            let new_id = dir_remap[idx];
            if new_id == NO_PARENT {
                continue;
            }
            let parent = if dir.parent == NO_PARENT {
                NO_PARENT
            } else {
                dir_remap[dir.parent as usize]
            };
            new_dirs[new_id as usize].parent = parent;
        }

        // Lookup over compacted directories for deduplicating folder name spans.
        let mut new_dir_lookup = DirChildLookup::default();
        new_dir_lookup.rebuild(&new_dirs, &new_pool);
        let mut new_files = Vec::with_capacity(self.alive_files);
        let mut new_meta = self.meta.as_ref().map(|_| FileMetaTable::new_empty(0));
        if let Some(m) = &mut new_meta {
            m.size_lo.reserve(self.alive_files);
            m.modified_lo.reserve(self.alive_files);
            m.created_lo.reserve(self.alive_files);
        }
        let mut new_sparse_created: HashMap<u32, u64> = HashMap::new();

        for (old_idx, node) in self.files.iter().enumerate() {
            if !node.is_alive() {
                continue;
            }
            let parent = if node.parent == NO_PARENT {
                NO_PARENT
            } else {
                let Some(&p) = dir_remap.get(node.parent as usize) else {
                    continue;
                };
                if p == NO_PARENT {
                    continue;
                }
                p
            };
            let name = slice_str(&self.pool, node.name_off, node.name_len);
            let category = node.category();
            let is_dir = node.is_dir();
            let shared_span = if is_dir {
                new_dir_lookup
                    .find_child(parent, name, &new_dirs, &new_pool)
                    .and_then(|did| new_dirs.get(did as usize))
                    .map(|d| (d.name_off, d.name_len))
                    .filter(|&(off, len)| slice_str(&new_pool, off, len) == name)
            } else {
                None
            };
            let (name_off, name_len) =
                shared_span.unwrap_or_else(|| push_pool_span(&mut new_pool, name));
            let new_idx = new_files.len();
            new_files.push(FileNode {
                search_letters: node.search_letters,
                parent,
                name_off,
                name_len,
                flags_cat: pack_flags_cat(node.flags(), category, true),
            });
            remap[old_idx] = new_idx as u32;
            if let Some(m) = &mut new_meta {
                if let Some(old_m) = &self.meta {
                    m.push_default();
                    m.set_size(new_idx, old_m.size(old_idx));
                    m.set_modified(new_idx, old_m.modified(old_idx));
                    m.set_created(new_idx, old_m.created(old_idx).unwrap_or(0));
                }
            } else if let Some(&ts) = self.sparse_created.get(&(old_idx as u32))
                && ts != 0
            {
                new_sparse_created.insert(new_idx as u32, ts);
            }
        }

        self.pool = new_pool;
        self.dirs = new_dirs;
        self.files = new_files;
        self.dir_lookup = new_dir_lookup;
        self.meta = new_meta;
        self.sparse_created = new_sparse_created;
        self.nonstandard_dir_names = self
            .dirs
            .iter()
            .any(|d| !is_standard_dir_seg_name(slice_str(&self.pool, d.name_off, d.name_len)));
        self.alive_dirs = self.dirs.len();
        self.alive_files = self.files.len();
        self.alive_regular_files = self.files.iter().filter(|f| !f.is_dir()).count();
        if let Some(lookup) = &mut self.lookup {
            lookup.rebuild(&self.files, &self.pool);
        }
        self.shrink_to_fit();
        remap
    }

    /// Runs [`Self::compact_in_place`] when tombstoned slots exceed 25% and exceed 1024 slots.
    pub fn maybe_compact(&mut self) {
        self.maybe_compact_with_remap();
    }

    /// Same trigger condition as [`Self::maybe_compact`]; returns remap when compaction ran.
    pub fn maybe_compact_with_remap(&mut self) -> Option<Vec<u32>> {
        let dirs_fragmented = self.dirs.len() > 1024 && self.alive_dirs * 4 < self.dirs.len() * 3;
        let files_fragmented =
            self.files.len() > 1024 && self.alive_files * 4 < self.files.len() * 3;
        if dirs_fragmented || files_fragmented {
            Some(self.compact_in_place_with_remap())
        } else {
            None
        }
    }

    /// Replaces the set of explicitly configured root directories preserved during pruning.
    pub fn set_explicit_roots(&mut self, roots: &[PathBuf]) {
        self.explicit_root_keys.clear();
        for root in roots {
            self.add_explicit_root(root);
        }
    }

    /// Registers an explicitly configured root directory preserved against hidden/system pruning.
    pub fn add_explicit_root(&mut self, path: &Path) {
        let key = normalize_path_for_match(path);
        if !key.is_empty() {
            self.explicit_root_keys.insert(key);
        }
    }

    /// Replaces the launcher app entries, deduplicating by normalized path.
    pub fn replace_apps(&mut self, apps: Vec<FileEntry>) {
        self.replace_launcher_apps(apps.into_iter().map(crate::LauncherApp::from).collect());
    }

    pub fn replace_launcher_apps(&mut self, apps: Vec<crate::LauncherApp>) {
        self.bump_revision();
        let mut seen = HashSet::with_capacity(apps.len());
        self.apps = apps
            .into_iter()
            .filter_map(|mut app| {
                let key = app.key();
                if key.is_empty() || !seen.insert(key) {
                    return None;
                }
                if let crate::LauncherApp::File { entry, .. } = &mut app
                    && entry.id == 0
                {
                    entry.id = self.alloc_id();
                }
                Some(app)
            })
            .collect();
    }

    pub fn apps(&self) -> Vec<FileEntry> {
        self.apps
            .iter()
            .filter_map(|app| app.file().cloned())
            .collect()
    }

    /// Inserts (or revives) a directory node and returns its arena ID.
    pub fn insert_dir(&mut self, parent: u32, name: &str, is_hidden: bool, is_system: bool) -> u32 {
        self.bump_revision();
        let flags = build_flags(name, is_hidden, is_system, true);
        let simple_seg = is_standard_dir_seg_name(name);
        let existing = if simple_seg {
            self.dir_lookup
                .find_child(parent, name, &self.dirs, &self.pool)
        } else {
            let full_path = self.materialize_path(parent, name);
            let key = normalize_dir_key(&full_path);
            self.dir_id_by_key(&key)
        };

        if let Some(existing_id) = existing.filter(|&id| (id as usize) < self.dirs.len()) {
            let old = self.dirs[existing_id as usize];
            // 仅同一父槽位才允许改名；整路径命中已分层节点时保留其短段名，防止重复拼接父路径。
            if old.parent == parent && self.pool_str(old.name_off, old.name_len) != name {
                let replacement = self.intern_raw(name);
                {
                    let node = &mut self.dirs[existing_id as usize];
                    node.name_off = replacement.0;
                    node.name_len = replacement.1;
                }
                self.dir_lookup.rebuild(&self.dirs, &self.pool);
            }
            let node = &mut self.dirs[existing_id as usize];
            if !node.alive {
                node.alive = true;
                self.alive_dirs += 1;
            }
            node.flags = flags;
            return existing_id;
        }

        let (name_off, name_len) = self.intern_raw(name);
        let id = self.dirs.len() as u32;
        self.dirs.push(DirNode {
            parent,
            name_off,
            name_len,
            flags,
            alive: true,
        });
        if !simple_seg {
            self.nonstandard_dir_names = true;
        }
        if self.dirs.len() > self.dir_lookup.heads.len() {
            self.dir_lookup.rebuild(&self.dirs, &self.pool);
        } else {
            self.dir_lookup.push(id, &self.dirs, &self.pool);
        }
        self.alive_dirs += 1;
        id
    }

    /// Inserts a file (or folder if `category == FileCategory::Folder`) node and returns its legacy ID.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_file(
        &mut self,
        parent: u32,
        name: &str,
        ext: &str,
        category: FileCategory,
        size_bytes: u64,
        modified_ts: i64,
        is_hidden: bool,
        is_system: bool,
    ) -> u64 {
        let id = self.alloc_id();
        self.insert_file_returning_index(
            parent,
            name,
            ext,
            category,
            size_bytes,
            modified_ts,
            is_hidden,
            is_system,
        );
        id
    }

    /// Inserts a file entry and returns its slot index directly in `self.files`.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_file_returning_index(
        &mut self,
        parent: u32,
        name: &str,
        _ext: &str,
        category: FileCategory,
        size_bytes: u64,
        modified_ts: i64,
        is_hidden: bool,
        is_system: bool,
    ) -> usize {
        self.bump_revision();
        let is_dir = category == FileCategory::Folder;
        let (name_off, name_len) = self.intern_file_name_span(parent, name, is_dir);
        let flags = build_flags(name, is_hidden, is_system, is_dir);
        self.files.push(FileNode {
            search_letters: crate::search::name_letters(name),
            parent,
            name_off,
            name_len,
            flags_cat: pack_flags_cat(flags, category, true),
        });
        let idx = self.files.len() - 1;
        if let Some(meta) = &mut self.meta {
            meta.push_default();
            meta.set_size(idx, size_bytes);
            meta.set_modified(idx, modified_ts);
        } else if size_bytes != 0 || modified_ts != 0 {
            self.ensure_meta();
            if let Some(meta) = &mut self.meta {
                meta.set_size(idx, size_bytes);
                meta.set_modified(idx, modified_ts);
            }
        }
        if let Some(lookup) = self.lookup.as_mut() {
            if self.files.len() > lookup.heads.len() {
                lookup.rebuild(&self.files, &self.pool);
            } else {
                lookup.push(&self.files[idx], &self.pool);
            }
        }
        self.alive_files += 1;
        self.alive_regular_files += usize::from(!is_dir);
        idx
    }

    /// Inserts or updates a file (or folder) under `parent` returning its `files` slot index.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_file_returning_index(
        &mut self,
        parent: u32,
        name: &str,
        ext: &str,
        category: FileCategory,
        size_bytes: u64,
        modified_ts: i64,
        is_hidden: bool,
        is_system: bool,
        created_ts: Option<u64>,
    ) -> usize {
        self.bump_revision();
        let is_dir = category == FileCategory::Folder;
        if let Some(idx) = self.revive_file_index(parent, name, is_dir) {
            self.update_file_node(
                idx,
                ext,
                category,
                size_bytes,
                modified_ts,
                is_hidden,
                is_system,
            );
            if created_ts.is_some() {
                self.set_created_ts(idx, created_ts);
            }
            idx
        } else {
            let idx = self.insert_file_returning_index(
                parent,
                name,
                ext,
                category,
                size_bytes,
                modified_ts,
                is_hidden,
                is_system,
            );
            if created_ts.is_some() {
                self.set_created_ts(idx, created_ts);
            }
            idx
        }
    }

    /// Marks the file slot at `idx` dead in O(1) without compaction.
    pub fn remove_file_by_index(&mut self, idx: usize) -> bool {
        let Some(node) = self.files.get_mut(idx) else {
            return false;
        };
        if !node.is_alive() {
            return false;
        }
        let is_dir = node.is_dir();
        node.set_alive(false);
        self.alive_files = self.alive_files.saturating_sub(1);
        if !is_dir {
            self.alive_regular_files = self.alive_regular_files.saturating_sub(1);
        }
        self.bump_revision();
        true
    }

    #[inline]
    pub fn is_file_alive(&self, idx: usize) -> bool {
        self.files.get(idx).is_some_and(FileNode::is_alive)
    }

    #[inline]
    pub fn size_bytes(&self, idx: usize) -> u64 {
        match &self.meta {
            Some(meta) if idx < self.files.len() => meta.size(idx),
            _ => 0,
        }
    }

    #[inline]
    pub fn modified_ts(&self, idx: usize) -> i64 {
        match &self.meta {
            Some(meta) if idx < self.files.len() => meta.modified(idx),
            _ => 0,
        }
    }

    /// Inserts or updates a file or directory entry by path.
    pub fn upsert_entry(&mut self, entry: &FileEntry) {
        self.upsert_entry_with_created(entry, None);
    }

    pub fn created_ts(&self, file_idx: usize) -> Option<u64> {
        let node = self.files.get(file_idx)?;
        if !node.is_alive() {
            return None;
        }
        if let Some(meta) = &self.meta {
            meta.created(file_idx)
        } else {
            self.sparse_created
                .get(&(file_idx as u32))
                .copied()
                .filter(|ts| *ts != 0)
        }
    }

    pub(crate) fn set_created_ts(&mut self, file_idx: usize, created: Option<u64>) {
        let Some(ts) = created else { return };
        if file_idx >= self.files.len() {
            return;
        }
        self.bump_revision();
        if let Some(meta) = &mut self.meta {
            meta.set_created(file_idx, ts);
        } else if ts != 0 {
            self.sparse_created.insert(file_idx as u32, ts);
        }
    }

    pub(crate) fn set_last_created_ts(&mut self, created: Option<u64>) {
        if let Some(last) = self.files.len().checked_sub(1) {
            self.set_created_ts(last, created);
        }
    }

    pub fn upsert_entry_with_created(&mut self, entry: &FileEntry, created_ts: Option<u64>) {
        let parent_str = if entry.parent_dir.is_empty() {
            Path::new(&entry.path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            entry.parent_dir.clone()
        };

        let parent_id = if parent_str.is_empty() {
            NO_PARENT
        } else {
            self.ensure_dir_chain(Path::new(&parent_str))
        };

        if entry.is_dir {
            self.insert_dir(parent_id, &entry.name, entry.is_hidden, entry.is_system);
        }

        let category = if entry.is_dir {
            FileCategory::Folder
        } else {
            entry.category
        };
        self.upsert_file_returning_index(
            parent_id,
            &entry.name,
            if entry.is_dir {
                ""
            } else {
                entry.extension.as_str()
            },
            category,
            entry.size_bytes,
            entry.modified_ts,
            entry.is_hidden,
            entry.is_system,
            created_ts,
        );
    }

    /// Marks the file or directory subtree at `path` as dead.
    pub fn remove_path(&mut self, path: &Path) {
        self.bump_revision();
        let key = normalize_path_for_match(path);
        if let Some(dir_id) = self.dir_id_by_key(&key)
            && self.dirs[dir_id as usize].alive
        {
            self.remove_dir_subtree(dir_id);
            return;
        }

        let Some(name) = path.file_name().map(|s| s.to_string_lossy()) else {
            return;
        };
        let parent_id = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                let pkey = normalize_path_for_match(parent);
                match self.dir_id_by_key(&pkey) {
                    Some(id) => id,
                    None => return,
                }
            }
            _ => NO_PARENT,
        };

        let mut to_kill = Vec::new();
        if let Some(lookup) = &self.lookup {
            for idx in lookup.candidates(parent_id, &name) {
                let node = &self.files[idx];
                if node.is_alive()
                    && node.parent == parent_id
                    && names_equal(
                        slice_str(&self.pool, node.name_off, node.name_len),
                        name.as_ref(),
                    )
                {
                    to_kill.push(idx);
                }
            }
        } else {
            // Low-frequency single-file removal on compact USN stores: linear scan with
            // identical predicate and zero extra hash-table memory.
            for (idx, node) in self.files.iter().enumerate() {
                if node.is_alive()
                    && node.parent == parent_id
                    && names_equal(
                        slice_str(&self.pool, node.name_off, node.name_len),
                        name.as_ref(),
                    )
                {
                    to_kill.push(idx);
                }
            }
        }
        for idx in to_kill {
            self.remove_file_by_index(idx);
        }
    }

    /// Prunes all indexed entries matching `matcher` in memory without scanning disk.
    ///
    /// Returns the number of alive file/folder entries removed.
    pub fn prune(&mut self, matcher: &ExclusionMatcher) -> usize {
        let pruned = self.prune_no_compact(matcher);
        self.maybe_compact();
        pruned
    }

    /// Same as [`Self::prune`] without implicit compaction (callers holding file indices
    /// must follow up with [`Self::maybe_compact_with_remap`] and broadcast the remap).
    pub fn prune_no_compact(&mut self, matcher: &ExclusionMatcher) -> usize {
        self.bump_revision();
        let dir_count = self.dirs.len();
        // The directory arena also stores synthetic ancestors for path reconstruction.
        // Apply user/system protections there but let an explicit root override dev presets.
        let mut root_chain = vec![false; dir_count];
        for root in &self.explicit_root_keys {
            if let Some(id) = self.dir_id_by_key(root) {
                let mut cur = id;
                while cur != NO_PARENT && (cur as usize) < dir_count && !root_chain[cur as usize] {
                    root_chain[cur as usize] = true;
                    cur = self.dirs[cur as usize].parent;
                }
            }
        }

        // Adjacency lists for single-pass top-down exclusion propagation.
        let mut first_child = vec![NO_PARENT; dir_count];
        let mut next_sibling = vec![NO_PARENT; dir_count];
        let mut roots = Vec::new();
        for (i, d) in self.dirs.iter().enumerate() {
            if !d.alive {
                continue;
            }
            let p = d.parent;
            if p != NO_PARENT && (p as usize) < dir_count && p as usize != i {
                next_sibling[i] = first_child[p as usize];
                first_child[p as usize] = i as u32;
            } else {
                roots.push(i as u32);
            }
        }

        let mut dir_excluded = vec![false; dir_count];
        let mut visited = vec![false; dir_count];
        let mut dir_paths: Vec<Option<String>> = vec![None; dir_count];
        let mut stack: Vec<u32> = roots;
        while let Some(i) = stack.pop() {
            let iu = i as usize;
            if visited[iu] || !self.dirs[iu].alive {
                continue;
            }
            visited[iu] = true;
            let dir = self.dirs[iu];
            let name = slice_str(&self.pool, dir.name_off, dir.name_len);
            let full = self.materialize_dir(i);
            let is_hidden = (dir.flags & FLAG_HIDDEN) != 0;
            let is_system = (dir.flags & FLAG_SYSTEM) != 0;
            let is_root = dir.parent == NO_PARENT || root_chain[iu];
            let excluded = if is_root {
                matcher.should_exclude_root_dir(Path::new(&full), name)
            } else {
                matcher.should_exclude_child_dir(Path::new(&full), name, is_hidden, is_system)
            };
            dir_excluded[iu] = excluded;
            if !excluded {
                dir_paths[iu] = Some(full);
            }
            let mut child = first_child[iu];
            while child != NO_PARENT {
                let cu = child as usize;
                let next = next_sibling[cu];
                if self.dirs[cu].alive && !visited[cu] {
                    stack.push(child);
                }
                child = next;
            }
        }

        for (i, &excluded) in dir_excluded.iter().enumerate() {
            if (excluded || !visited[i]) && self.dirs[i].alive {
                self.dirs[i].alive = false;
                self.alive_dirs -= 1;
            }
        }

        let mut pruned_files = 0usize;
        let mut scratch = String::new();
        for idx in 0..self.files.len() {
            if !self.files[idx].is_alive() {
                continue;
            }
            let parent = self.files[idx].parent;
            let excluded = if parent != NO_PARENT
                && (parent as usize) < dir_count
                && (dir_excluded[parent as usize] || !self.dirs[parent as usize].alive)
            {
                true
            } else {
                let name = slice_str(
                    &self.pool,
                    self.files[idx].name_off,
                    self.files[idx].name_len,
                );
                let is_dir = self.files[idx].is_dir();
                let is_hidden = self.files[idx].is_hidden();
                let is_system = self.files[idx].is_system();

                scratch.clear();
                if parent != NO_PARENT
                    && (parent as usize) < dir_count
                    && let Some(dir_path) = dir_paths[parent as usize].as_deref()
                {
                    join_into(&mut scratch, dir_path, name);
                } else {
                    scratch.push_str(name);
                }
                let full_path = Path::new(&scratch);
                if is_dir {
                    let is_root = parent == NO_PARENT
                        || (!self.explicit_root_keys.is_empty()
                            && self
                                .explicit_root_keys
                                .contains(&normalize_dir_key(&scratch)));
                    if is_root {
                        matcher.should_exclude_root_dir(full_path, name)
                    } else {
                        matcher.should_exclude_child_dir(full_path, name, is_hidden, is_system)
                    }
                } else {
                    let ext = file_ext(name);
                    matcher.should_exclude_leaf_file(
                        full_path,
                        name,
                        ext,
                        self.size_bytes(idx),
                        is_hidden,
                        is_system,
                    )
                }
            };

            if excluded {
                let is_dir = self.files[idx].is_dir();
                self.files[idx].set_alive(false);
                self.alive_files = self.alive_files.saturating_sub(1);
                if !is_dir {
                    self.alive_regular_files = self.alive_regular_files.saturating_sub(1);
                }
                pruned_files += 1;
            }
        }

        pruned_files
    }

    /// Materializes a [`FileEntry`] for the file node at `idx`.
    pub fn materialize_entry(&self, idx: usize) -> FileEntry {
        let node = self.files[idx];
        let name = self.pool_str(node.name_off, node.name_len).to_owned();
        let is_dir = node.is_dir();
        let ext = if is_dir {
            String::new()
        } else {
            file_ext(&name).to_owned()
        };
        let parent_dir = if node.parent == NO_PARENT {
            String::new()
        } else {
            self.materialize_dir(node.parent)
        };
        let mut path = String::with_capacity(parent_dir.len() + name.len() + 1);
        if node.parent == NO_PARENT {
            path.push_str(&name);
        } else {
            join_into(&mut path, &parent_dir, &name);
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

    /// Reconstructs the full path for `name` under `parent`.
    pub fn materialize_path(&self, parent: u32, name: &str) -> String {
        if parent == NO_PARENT {
            return name.to_owned();
        }
        let dir_path = self.materialize_dir(parent);
        let mut out = String::with_capacity(dir_path.len() + 1 + name.len());
        join_into(&mut out, &dir_path, name);
        out
    }

    /// Reconstructs the full path of directory `dir_id`.
    pub fn materialize_dir(&self, dir_id: u32) -> String {
        let mut segments = Vec::new();
        let mut cur = dir_id;
        while cur != NO_PARENT {
            let Some(dir) = self.dirs.get(cur as usize) else {
                break;
            };
            segments.push(self.pool_str(dir.name_off, dir.name_len));
            let next = dir.parent;
            if next != NO_PARENT && segments.len() > self.dirs.len() {
                break;
            }
            cur = next;
        }
        let mut out = String::new();
        for seg in segments.into_iter().rev() {
            if out.is_empty() {
                out.push_str(seg);
            } else {
                append_segment(&mut out, seg);
            }
        }
        out
    }

    /// Keeps entries under the new roots and the ancestors needed to build their paths.
    /// Discovered application entries are managed separately.
    pub fn retain_roots(&mut self, roots: &[PathBuf]) -> usize {
        let removed = self.retain_roots_no_compact(roots);
        self.maybe_compact();
        removed
    }

    /// Same as [`Self::retain_roots`] without implicit compaction.
    pub fn retain_roots_no_compact(&mut self, roots: &[PathBuf]) -> usize {
        self.bump_revision();
        use crate::engine::{is_same_or_descendant, normalize_root_key};

        let old_len = self.len();
        let keys: Vec<_> = roots.iter().map(|root| normalize_root_key(root)).collect();
        let covered = |path: &str| keys.iter().any(|key| is_same_or_descendant(path, key));
        let needed =
            |path: &str| covered(path) || keys.iter().any(|key| is_same_or_descendant(key, path));
        let mut covered_dirs = vec![false; self.dirs.len()];
        for id in 0..self.dirs.len() {
            if !self.dirs[id].alive {
                continue;
            }
            let full = self.materialize_dir(id as u32);
            let key = normalize_dir_key(&full);
            covered_dirs[id] = covered(&key);
            if !needed(&key) {
                self.dirs[id].alive = false;
                self.alive_dirs -= 1;
            }
        }
        let mut to_kill = Vec::new();
        for (i, node) in self.files.iter().enumerate() {
            if !node.is_alive() || (node.parent != NO_PARENT && covered_dirs[node.parent as usize])
            {
                continue;
            }
            // A folder result is stored under its parent, including a selected root.
            let name = self.pool_str(node.name_off, node.name_len);
            let keep = (node.parent == NO_PARENT || node.is_dir())
                && covered(&normalize_root_key(Path::new(
                    &self.materialize_path(node.parent, name),
                )));
            if !keep {
                to_kill.push(i);
            }
        }
        for i in to_kill {
            self.remove_file_by_index(i);
        }
        self.set_explicit_roots(roots);
        old_len - self.len()
    }

    /// Counts indexed files, excluding directory results and discovered applications.
    pub fn file_count(&self) -> usize {
        self.alive_regular_files
    }

    /// Returns the number of alive file (and folder) entries in the arena.
    pub fn len(&self) -> usize {
        self.alive_files
    }

    /// Returns `true` when there are no alive file entries.
    pub fn is_empty(&self) -> bool {
        self.alive_files == 0
    }

    /// Returns the number of alive directory nodes in the arena.
    pub fn dir_count(&self) -> usize {
        self.alive_dirs
    }

    /// Estimates heap memory used by the arena buffers (excluding app entries).
    pub fn estimated_bytes(&self) -> usize {
        let root_keys: usize = self.explicit_root_keys.iter().map(|k| k.capacity()).sum();
        let meta_bytes = self.meta.as_ref().map_or(0, FileMetaTable::estimated_bytes);
        self.pool.capacity()
            + self.dirs.capacity() * std::mem::size_of::<DirNode>()
            + self.files.capacity() * std::mem::size_of::<FileNode>()
            + self.lookup.as_ref().map_or(0, |lookup| {
                (lookup.heads.capacity() + lookup.next.capacity()) * std::mem::size_of::<u32>()
            })
            + self.dir_lookup.estimated_bytes()
            + meta_bytes
            + self.sparse_created.capacity() * std::mem::size_of::<(u32, u64)>()
            + self.explicit_root_keys.capacity() * std::mem::size_of::<String>()
            + root_keys
    }

    /// Streams a schema v4 snapshot header + compacted body directly into `w`
    /// without materializing an intermediate string pool or snapshot node vectors.
    pub(crate) fn write_v4_stream<W: Write>(
        &self,
        w: &mut LimitedWriter<W, MAX_SNAPSHOT_BYTES>,
        saved_at_ts: i64,
        exclusion_hash: u64,
        norm_roots: &[String],
        volume_keys: &[String],
    ) -> io::Result<()> {
        let has_meta = self.meta.is_some();
        let mut explicit_root_keys: Vec<String> = self.explicit_root_keys.iter().cloned().collect();
        explicit_root_keys.sort_unstable();

        if self.alive_dirs == self.dirs.len()
            && self.alive_files == self.files.len()
            && self.dirs.len() < NO_PARENT as usize
        {
            let pool_len = u32::try_from(self.pool.len()).map_err(|_| limit_exceeded_io_error())?;
            let dir_count =
                u32::try_from(self.dirs.len()).map_err(|_| limit_exceeded_io_error())?;
            let file_count =
                u32::try_from(self.files.len()).map_err(|_| limit_exceeded_io_error())?;
            write_v4_header(
                w,
                &V4HeaderInfo {
                    saved_at_ts,
                    exclusion_hash,
                    roots: norm_roots,
                    volume_keys,
                    explicit_root_keys: &explicit_root_keys,
                    next_id: self.next_id,
                    has_meta,
                    pool_len,
                    dir_count,
                    file_count,
                },
            )?;

            w.write_all(self.pool.as_bytes())?;
            for dir in &self.dirs {
                w.write_all(&encode_dir_record(
                    dir.parent,
                    dir.name_off,
                    dir.name_len,
                    dir.flags,
                ))?;
            }
            for (idx, node) in self.files.iter().enumerate() {
                let mut rec = [0u8; FILE_FIXED_BYTES as usize];
                rec[0..4].copy_from_slice(&node.parent.to_le_bytes());
                rec[4..8].copy_from_slice(&node.name_off.to_le_bytes());
                rec[8..10].copy_from_slice(&node.name_len.to_le_bytes());
                rec[10] = category_to_u8(node.category());
                rec[11] = node.flags();
                w.write_all(&rec)?;
                if has_meta {
                    let meta = self.meta.as_ref().expect("has_meta implies meta table");
                    let mut m = [0u8; FILE_META_BYTES as usize];
                    m[0..8].copy_from_slice(&meta.size(idx).to_le_bytes());
                    m[8..16].copy_from_slice(&meta.modified(idx).to_le_bytes());
                    m[16..24].copy_from_slice(&meta.created(idx).unwrap_or(0).to_le_bytes());
                    w.write_all(&m)?;
                }
            }
            if !has_meta {
                let file_limit = file_count as usize;
                let sparse_count = self
                    .sparse_created
                    .iter()
                    .filter(|(k, ts)| **ts != 0 && (**k as usize) < file_limit)
                    .count();
                w.write_all(&(sparse_count as u32).to_le_bytes())?;
                for (&k, &ts) in &self.sparse_created {
                    if ts != 0 && (k as usize) < file_limit {
                        let mut rec = [0u8; SPARSE_RECORD_BYTES as usize];
                        rec[0..4].copy_from_slice(&k.to_le_bytes());
                        rec[4..12].copy_from_slice(&ts.to_le_bytes());
                        w.write_all(&rec)?;
                    }
                }
            }
            return Ok(());
        }

        // Tombstone path: compute 3-color reachable directory set and remaps first.
        let dir_len = self.dirs.len();
        let mut state = vec![0u8; dir_len];
        let mut chain = Vec::new();
        for start in 0..dir_len {
            if state[start] >= 2 {
                continue;
            }
            chain.clear();
            let mut cur = start;
            let valid = loop {
                if cur >= dir_len || !self.dirs[cur].alive {
                    break false;
                }
                match state[cur] {
                    2 => break true,
                    3 | 1 => break false,
                    _ => {
                        state[cur] = 1;
                        chain.push(cur);
                        let parent = self.dirs[cur].parent;
                        if parent == NO_PARENT {
                            break true;
                        }
                        let parent_idx = parent as usize;
                        if parent_idx >= dir_len {
                            break false;
                        }
                        cur = parent_idx;
                    }
                }
            };
            let final_state = if valid { 2 } else { 3 };
            for idx in chain.drain(..) {
                state[idx] = final_state;
            }
        }
        drop(chain);

        let mut dir_remap = vec![NO_PARENT; dir_len];
        let mut dir_new_spans: Vec<(u32, u16)> = Vec::new();
        for idx in 0..dir_len {
            if state[idx] == 2 {
                if dir_new_spans.len() >= NO_PARENT as usize {
                    return Err(limit_exceeded_io_error());
                }
                dir_remap[idx] = dir_new_spans.len() as u32;
                dir_new_spans.push((0, 0));
            }
        }

        // Precomputed shared-span lookup keyed by (remapped parent, old off, old len)
        // so Folder FileNodes pointing at a live DirNode's span share its bytes.
        let mut shared_span_map: HashMap<(u32, u32, u16), (u32, u16)> =
            HashMap::with_capacity(dir_new_spans.len());
        let mut pool_cursor = 0u64;
        for (idx, dir) in self.dirs.iter().enumerate() {
            let new_id = dir_remap[idx];
            if new_id == NO_PARENT {
                continue;
            }
            let new_parent = if dir.parent == NO_PARENT {
                NO_PARENT
            } else {
                let Some(&p) = dir_remap.get(dir.parent as usize) else {
                    return Err(limit_exceeded_io_error());
                };
                if p == NO_PARENT {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "reachable dir has unmapped parent",
                    ));
                }
                p
            };
            let new_off = u32::try_from(pool_cursor).map_err(|_| limit_exceeded_io_error())?;
            pool_cursor += u64::from(dir.name_len);
            if pool_cursor > MAX_SNAPSHOT_BYTES as u64 {
                return Err(limit_exceeded_io_error());
            }
            let span = (new_off, dir.name_len);
            dir_new_spans[new_id as usize] = span;
            shared_span_map.insert((new_parent, dir.name_off, dir.name_len), span);
        }
        drop(state);

        let mut file_remap = vec![u32::MAX; self.files.len()];
        let mut file_new_spans: Vec<(u32, u16)> = Vec::new();
        // Source span in `self.pool` to emit bytes from, or `(u32::MAX, 0)` when shared.
        let mut file_src_spans: Vec<(u32, u16)> = Vec::new();
        for (old_idx, node) in self.files.iter().enumerate() {
            if !node.is_alive() {
                continue;
            }
            let new_parent = if node.parent == NO_PARENT {
                NO_PARENT
            } else {
                let Some(&p) = dir_remap.get(node.parent as usize) else {
                    continue;
                };
                if p == NO_PARENT {
                    continue;
                }
                p
            };
            if file_new_spans.len() as u64 >= u64::from(u32::MAX) {
                return Err(limit_exceeded_io_error());
            }
            let shared = if node.is_dir() {
                shared_span_map.get(&(new_parent, node.name_off, node.name_len))
            } else {
                None
            };
            let (new_span, src_span) = if let Some(&span) = shared {
                (span, (u32::MAX, 0))
            } else {
                let off = u32::try_from(pool_cursor).map_err(|_| limit_exceeded_io_error())?;
                pool_cursor += u64::from(node.name_len);
                if pool_cursor > MAX_SNAPSHOT_BYTES as u64 {
                    return Err(limit_exceeded_io_error());
                }
                ((off, node.name_len), (node.name_off, node.name_len))
            };
            let new_idx = file_new_spans.len() as u32;
            file_new_spans.push(new_span);
            file_src_spans.push(src_span);
            file_remap[old_idx] = new_idx;
        }
        drop(shared_span_map);

        let pool_len = u32::try_from(pool_cursor).map_err(|_| limit_exceeded_io_error())?;
        let dir_count =
            u32::try_from(dir_new_spans.len()).map_err(|_| limit_exceeded_io_error())?;
        let file_count =
            u32::try_from(file_new_spans.len()).map_err(|_| limit_exceeded_io_error())?;

        write_v4_header(
            w,
            &V4HeaderInfo {
                saved_at_ts,
                exclusion_hash,
                roots: norm_roots,
                volume_keys,
                explicit_root_keys: &explicit_root_keys,
                next_id: self.next_id,
                has_meta,
                pool_len,
                dir_count,
                file_count,
            },
        )?;

        // Emit compacted string pool: all surviving dir names first, then unshared file names.
        let pool_bytes = self.pool.as_bytes();
        for (idx, dir) in self.dirs.iter().enumerate() {
            if dir_remap[idx] == NO_PARENT {
                continue;
            }
            w.write_all(slice_str(&self.pool, dir.name_off, dir.name_len).as_bytes())?;
        }
        for &new_idx in file_remap.iter().filter(|&&n| n != u32::MAX) {
            let (src_off, src_len) = file_src_spans[new_idx as usize];
            if src_off != u32::MAX {
                w.write_all(&pool_bytes[src_off as usize..(src_off as usize) + src_len as usize])?;
            }
        }

        // Emit compacted directory records.
        for (idx, dir) in self.dirs.iter().enumerate() {
            let new_id = dir_remap[idx];
            if new_id == NO_PARENT {
                continue;
            }
            let parent = if dir.parent == NO_PARENT {
                NO_PARENT
            } else {
                dir_remap[dir.parent as usize]
            };
            let (name_off, name_len) = dir_new_spans[new_id as usize];
            w.write_all(&encode_dir_record(parent, name_off, name_len, dir.flags))?;
        }

        // Emit compacted file records.
        let meta_table = self.meta.as_ref();
        for (old_idx, node) in self.files.iter().enumerate() {
            let new_idx = file_remap[old_idx];
            if new_idx == u32::MAX {
                continue;
            }
            let parent = if node.parent == NO_PARENT {
                NO_PARENT
            } else {
                dir_remap[node.parent as usize]
            };
            let (name_off, name_len) = file_new_spans[new_idx as usize];
            let mut rec = [0u8; FILE_FIXED_BYTES as usize];
            rec[0..4].copy_from_slice(&parent.to_le_bytes());
            rec[4..8].copy_from_slice(&name_off.to_le_bytes());
            rec[8..10].copy_from_slice(&name_len.to_le_bytes());
            rec[10] = category_to_u8(node.category());
            rec[11] = node.flags();
            w.write_all(&rec)?;
            if let Some(meta) = meta_table {
                let mut m = [0u8; FILE_META_BYTES as usize];
                m[0..8].copy_from_slice(&meta.size(old_idx).to_le_bytes());
                m[8..16].copy_from_slice(&meta.modified(old_idx).to_le_bytes());
                m[16..24].copy_from_slice(&meta.created(old_idx).unwrap_or(0).to_le_bytes());
                w.write_all(&m)?;
            }
        }

        if meta_table.is_none() {
            let file_limit = file_count as usize;
            let mut sparse_count = 0u32;
            for (&old_idx, &ts) in &self.sparse_created {
                let new_idx = file_remap
                    .get(old_idx as usize)
                    .copied()
                    .unwrap_or(u32::MAX);
                if new_idx != u32::MAX && (new_idx as usize) < file_limit && ts != 0 {
                    sparse_count = sparse_count.saturating_add(1);
                }
            }
            w.write_all(&sparse_count.to_le_bytes())?;
            for (&old_idx, &ts) in &self.sparse_created {
                let new_idx = file_remap
                    .get(old_idx as usize)
                    .copied()
                    .unwrap_or(u32::MAX);
                if new_idx != u32::MAX && (new_idx as usize) < file_limit && ts != 0 {
                    let mut rec = [0u8; SPARSE_RECORD_BYTES as usize];
                    rec[0..4].copy_from_slice(&new_idx.to_le_bytes());
                    rec[4..12].copy_from_slice(&ts.to_le_bytes());
                    w.write_all(&rec)?;
                }
            }
        }

        Ok(())
    }

    /// Reads and validates the v4 body into local buffers before replacing arena
    /// contents (preserving existing launcher apps). `store` is untouched on error.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_v4_body<R: Read>(
        &mut self,
        reader: &mut LimitedReader<R, MAX_SNAPSHOT_BYTES>,
        pool_len: u32,
        dir_count: u32,
        file_count: u32,
        has_meta: bool,
        next_id: u64,
        explicit_root_keys: Vec<String>,
    ) -> io::Result<(usize, usize)> {
        if pool_len as usize > reader.remaining() {
            return Err(invalid_data_io_error("pool_len exceeds remaining budget"));
        }
        let pool_size = pool_len as usize;
        let mut pool_bytes = vec![0u8; pool_size];
        reader.read_exact(&mut pool_bytes)?;
        let pool = String::from_utf8(pool_bytes)
            .map_err(|_| invalid_data_io_error("snapshot string pool is not valid UTF-8"))?;

        let dir_count_usize = dir_count as usize;
        let file_count_usize = file_count as usize;
        if dir_count_usize >= NO_PARENT as usize {
            return Err(invalid_data_io_error("dir_count exceeds addressable range"));
        }
        let file_rec_size = if has_meta {
            FILE_FIXED_BYTES + FILE_META_BYTES
        } else {
            FILE_FIXED_BYTES
        };
        let min_body_bytes = u64::from(dir_count) * DIR_RECORD_BYTES
            + u64::from(file_count) * file_rec_size
            + if has_meta { 0 } else { 4 };
        if min_body_bytes > reader.remaining() as u64 {
            return Err(invalid_data_io_error(
                "dir/file counts exceed remaining byte budget",
            ));
        }

        let mut dirs = Vec::with_capacity(dir_count_usize);
        for _ in 0..dir_count_usize {
            let rec = read_arr::<11, _>(reader)?;
            let parent = le_u32(&rec, 0);
            let name_off = le_u32(&rec, 4);
            let name_len = le_u16(&rec, 8);
            let flags = rec[10];
            if parent != NO_PARENT && (parent as usize) >= dir_count_usize {
                return Err(invalid_data_io_error("directory parent out of bounds"));
            }
            validate_span(&pool, name_off, name_len)
                .map_err(|e| invalid_data_io_error(e.to_string()))?;
            dirs.push(DirNode {
                parent,
                name_off,
                name_len,
                flags,
                alive: true,
            });
        }

        // O(N) iterative 3-color cycle detection.
        let mut state = vec![0u8; dirs.len()];
        let mut chain = Vec::new();
        for start in 0..dirs.len() {
            if state[start] == 2 {
                continue;
            }
            chain.clear();
            let mut cur = start;
            loop {
                match state[cur] {
                    2 => break,
                    1 => {
                        return Err(invalid_data_io_error(
                            "snapshot contains cyclic directory parent chain",
                        ));
                    }
                    _ => {
                        state[cur] = 1;
                        chain.push(cur);
                        let parent = dirs[cur].parent;
                        if parent == NO_PARENT {
                            break;
                        }
                        cur = parent as usize;
                    }
                }
            }
            for idx in chain.drain(..) {
                state[idx] = 2;
            }
        }

        let mut files = Vec::with_capacity(file_count_usize);
        let mut meta: Option<FileMetaTable> = if has_meta {
            Some(FileMetaTable::new_empty(file_count_usize))
        } else {
            None
        };
        for idx in 0..file_count_usize {
            let rec = read_arr::<12, _>(reader)?;
            let parent = le_u32(&rec, 0);
            let name_off = le_u32(&rec, 4);
            let name_len = le_u16(&rec, 8);
            let category_tag = rec[10];
            let flags = rec[11];
            if parent != NO_PARENT && (parent as usize) >= dir_count_usize {
                return Err(invalid_data_io_error("file parent index out of bounds"));
            }
            validate_span(&pool, name_off, name_len)
                .map_err(|e| invalid_data_io_error(e.to_string()))?;
            let category = category_from_u8(category_tag).ok_or_else(|| {
                invalid_data_io_error(format!("invalid file category tag {category_tag}"))
            })?;
            if let Some(m) = &mut meta {
                let mrec = read_arr::<24, _>(reader)?;
                let size = le_u64(&mrec, 0);
                let modified = le_i64(&mrec, 8);
                let created = le_u64(&mrec, 16);
                m.set_size(idx, size);
                m.set_modified(idx, modified);
                m.set_created(idx, created);
            }
            let name = slice_str(&pool, name_off, name_len);
            files.push(FileNode {
                search_letters: crate::search::name_letters(name),
                parent,
                name_off,
                name_len,
                flags_cat: pack_flags_cat(flags, category, true),
            });
        }

        let mut sparse_created: HashMap<u32, u64> = HashMap::new();
        if !has_meta {
            let mut count_buf = [0u8; 4];
            reader.read_exact(&mut count_buf)?;
            let sparse_count = u32::from_le_bytes(count_buf);
            if sparse_count > file_count
                || (u64::from(sparse_count) * SPARSE_RECORD_BYTES) > reader.remaining() as u64
            {
                return Err(invalid_data_io_error(
                    "sparse created_ts count out of bounds",
                ));
            }
            let mut seen_sparse = HashSet::with_capacity(sparse_count as usize);
            for _ in 0..sparse_count {
                let rec = read_arr::<12, _>(reader)?;
                let file_idx = le_u32(&rec, 0);
                let ts = le_u64(&rec, 4);
                if (file_idx as usize) >= file_count_usize {
                    return Err(invalid_data_io_error(
                        "sparse created_ts file_idx out of bounds",
                    ));
                }
                if !seen_sparse.insert(file_idx) {
                    return Err(invalid_data_io_error(
                        "duplicate sparse created_ts file_idx",
                    ));
                }
                if ts != 0 {
                    sparse_created.insert(file_idx, ts);
                }
            }
        }

        let mut extra = [0u8; 1];
        if reader.read(&mut extra)? != 0 {
            return Err(invalid_data_io_error("trailing bytes after snapshot body"));
        }

        let explicit_root_keys: HashSet<String> = explicit_root_keys.into_iter().collect();
        let max_app_id = self
            .apps
            .iter()
            .filter_map(|a| a.file().map(|entry| entry.id))
            .max()
            .unwrap_or(0);
        let next_id = next_id
            .max(files.len() as u64 + 1)
            .max(max_app_id.saturating_add(1))
            .max(1);
        let alive_dirs = dirs.len();
        let alive_files = files.len();
        let alive_regular_files = files.iter().filter(|file| !file.is_dir()).count();
        let nonstandard_dir_names = dirs
            .iter()
            .any(|d| !is_standard_dir_seg_name(slice_str(&pool, d.name_off, d.name_len)));

        self.pool = pool;
        self.dirs = dirs;
        self.files = files;
        if let Some(lookup) = &mut self.lookup {
            lookup.rebuild(&self.files, &self.pool);
        }
        self.dir_lookup.rebuild(&self.dirs, &self.pool);
        self.meta = meta;
        self.sparse_created = sparse_created;
        self.nonstandard_dir_names = nonstandard_dir_names;
        self.explicit_root_keys = explicit_root_keys;
        self.next_id = next_id;
        self.alive_dirs = alive_dirs;
        self.alive_files = alive_files;
        self.alive_regular_files = alive_regular_files;
        self.shrink_to_fit();
        self.bump_revision();

        Ok((alive_regular_files, alive_dirs))
    }

    #[cfg(test)]
    pub(crate) fn export_snapshot(&self) -> Result<Vec<u8>> {
        let roots = vec![PathBuf::from(r"D:\__nianova_store_test_root__")];
        let cfg = crate::ExclusionConfig::default();
        let mut buf = Vec::new();
        let wrote = crate::snapshot::write_snapshot_stream(
            &mut buf,
            self,
            0,
            &roots,
            crate::snapshot::exclusion_config_hash(&cfg),
            &[],
        )?;
        if wrote {
            Ok(buf)
        } else {
            Err(NianovaError::InvalidInput(
                "snapshot exceeds size limit".into(),
            ))
        }
    }

    #[cfg(test)]
    pub(crate) fn load_snapshot(&mut self, bytes: impl AsRef<[u8]>) -> Result<(usize, usize)> {
        let roots = vec![PathBuf::from(r"D:\__nianova_store_test_root__")];
        let cfg = crate::ExclusionConfig::default();
        match crate::snapshot::read_snapshot_stream(bytes.as_ref(), self, &roots, &cfg, &[]) {
            crate::snapshot::SnapshotLoadStatus::Loaded {
                file_count,
                dir_count,
                ..
            } => Ok((file_count, dir_count)),
            other => Err(NianovaError::InvalidInput(format!(
                "invalid store snapshot: {other:?}"
            ))),
        }
    }

    pub(crate) fn files(&self) -> &[FileNode] {
        &self.files
    }

    pub(crate) fn dirs(&self) -> &[DirNode] {
        &self.dirs
    }

    pub(crate) fn apps_slice(&self) -> &[crate::LauncherApp] {
        &self.apps
    }

    pub(crate) fn pool_str(&self, off: u32, len: u16) -> &str {
        slice_str(&self.pool, off, len)
    }

    /// Visits alive directory nodes as `(normalized_key, dir_id)` pairs via DFS reusing
    /// a single path buffer. Returns `false` if `f` requested early termination.
    pub(crate) fn visit_directory_keys(&self, mut f: impl FnMut(&str, u32) -> bool) -> bool {
        let dir_len = self.dirs.len();
        if dir_len == 0 {
            return true;
        }
        let mut first_child = vec![NO_PARENT; dir_len];
        let mut next_sibling = vec![NO_PARENT; dir_len];
        let mut root_heads = Vec::new();
        for (i, d) in self.dirs.iter().enumerate() {
            if !d.alive {
                continue;
            }
            let p = d.parent;
            if p != NO_PARENT && (p as usize) < dir_len && p as usize != i {
                next_sibling[i] = first_child[p as usize];
                first_child[p as usize] = i as u32;
            } else {
                root_heads.push(i as u32);
            }
        }

        let mut visited = vec![false; dir_len];
        let mut buf = String::new();
        let mut norm = String::new();
        let mut children_buf: Vec<u32> = Vec::new();
        // Stack items: (dir_id, parent_buf_len).
        let mut stack: Vec<(u32, usize)> = root_heads.into_iter().map(|id| (id, 0)).collect();
        while let Some((id, plen)) = stack.pop() {
            let iu = id as usize;
            if iu >= dir_len || visited[iu] || !self.dirs[iu].alive {
                continue;
            }
            visited[iu] = true;
            let d = self.dirs[iu];
            if d.parent != NO_PARENT && (d.parent as usize) < dir_len && plen == 0 {
                // Non-root parent entry pushed through fallback root list.
                continue;
            }
            buf.truncate(plen.min(buf.len()));
            let name = self.pool_str(d.name_off, d.name_len);
            if buf.is_empty() {
                buf.push_str(name);
            } else {
                append_segment(&mut buf, name);
            }
            write_normalized_key_into(&buf, &mut norm);
            if !f(&norm, id) {
                return false;
            }
            let next_buf_len = buf.len();
            children_buf.clear();
            let mut c = first_child[iu];
            while c != NO_PARENT {
                let cu = c as usize;
                if self.dirs[cu].alive && !visited[cu] {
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

    pub(crate) fn dir_id_by_path(&self, normalized_dir_key: &str) -> Option<u32> {
        self.dir_id_by_key(normalized_dir_key)
    }

    fn dir_id_by_key(&self, key: &str) -> Option<u32> {
        if key.is_empty() {
            return None;
        }
        let norm_cow;
        let k = if key.contains('\\') || key.trim() != key {
            norm_cow = normalize_dir_key(key);
            norm_cow.as_str()
        } else {
            key
        };
        if let Some(id) = self.walk_dir_key(k) {
            return Some(id);
        }
        if self.nonstandard_dir_names {
            let mut dead_fallback = None;
            for (idx, d) in self.dirs.iter().enumerate() {
                let full = self.materialize_dir(idx as u32);
                if normalize_dir_key(&full) == k {
                    if d.alive {
                        return Some(idx as u32);
                    }
                    if dead_fallback.is_none() {
                        dead_fallback = Some(idx as u32);
                    }
                }
            }
            return dead_fallback;
        }
        None
    }

    fn walk_dir_key(&self, key: &str) -> Option<u32> {
        let b = key.as_bytes();
        let n = b.len();
        if n == 0 {
            return None;
        }
        if key == "/" || key == "\\" {
            return self
                .dir_lookup
                .find_child(NO_PARENT, key, &self.dirs, &self.pool);
        }
        let mut pos = 0usize;
        let mut parent: u32;
        if n >= 2 && b[0] == b'/' && b[1] == b'/' {
            // UNC prefix: consume through server/share (or server only if shorter).
            let mut slash_count = 0usize;
            let mut seg_end = n;
            for (i, &ch) in b.iter().enumerate().skip(2) {
                if ch == b'/' {
                    slash_count += 1;
                    if slash_count == 2 {
                        seg_end = i;
                        break;
                    }
                }
            }
            let seg = &key[..seg_end];
            parent = self
                .dir_lookup
                .find_child(NO_PARENT, seg, &self.dirs, &self.pool)?;
            pos = seg_end;
        } else if n >= 2 && b[1] == b':' {
            let seg2 = &key[..2];
            let mut found = None;
            if n >= 3 && b[2] == b'/' {
                found = self
                    .dir_lookup
                    .find_child(NO_PARENT, &key[..3], &self.dirs, &self.pool);
            }
            parent = found.or_else(|| {
                self.dir_lookup
                    .find_child(NO_PARENT, seg2, &self.dirs, &self.pool)
            })?;
            pos = 2;
        } else {
            parent = NO_PARENT;
        }

        loop {
            while pos < n && (b[pos] == b'/' || b[pos] == b'\\') {
                pos += 1;
            }
            if pos >= n {
                break;
            }
            let mut end = pos;
            while end < n && b[end] != b'/' && b[end] != b'\\' {
                end += 1;
            }
            let seg = &key[pos..end];
            let found = self
                .dir_lookup
                .find_child(parent, seg, &self.dirs, &self.pool)?;
            parent = found;
            pos = end;
        }

        if parent != NO_PARENT {
            Some(parent)
        } else {
            self.dir_lookup
                .find_child(NO_PARENT, key, &self.dirs, &self.pool)
        }
    }

    /// Ensures every directory along `dir_path` exists in the arena and returns its ID.
    pub(crate) fn ensure_dir_chain(&mut self, dir_path: &Path) -> u32 {
        self.bump_revision();
        let key = normalize_path_for_match(dir_path);
        if let Some(id) = self
            .dir_id_by_key(&key)
            .filter(|id| (*id as usize) < self.dirs.len())
        {
            let mut cur = id;
            let mut guard = 0usize;
            while cur != NO_PARENT && (cur as usize) < self.dirs.len() && guard <= self.dirs.len() {
                let node = &mut self.dirs[cur as usize];
                if !node.alive {
                    node.alive = true;
                    self.alive_dirs += 1;
                }
                cur = node.parent;
                guard += 1;
            }
            return id;
        }

        let mut ancestors: Vec<&Path> = dir_path
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        ancestors.reverse();

        let mut parent = NO_PARENT;
        for anc in ancestors {
            let seg = if anc.parent().is_none_or(|p| p.as_os_str().is_empty()) {
                anc.to_string_lossy()
            } else {
                anc.file_name()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_else(|| anc.to_string_lossy())
            };
            parent = self.insert_dir(parent, seg.as_ref(), false, false);
        }
        parent
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update_file_node(
        &mut self,
        idx: usize,
        _ext: &str,
        category: FileCategory,
        size_bytes: u64,
        modified_ts: i64,
        is_hidden: bool,
        is_system: bool,
    ) {
        if idx >= self.files.len() {
            return;
        }
        self.bump_revision();
        let name = self.pool_str(self.files[idx].name_off, self.files[idx].name_len);
        let is_dir = self.files[idx].is_dir();
        let flags = build_flags(name, is_hidden, is_system, is_dir);
        let node = &mut self.files[idx];
        node.set_category(category);
        node.set_flags(flags);
        if let Some(meta) = &mut self.meta {
            meta.set_size(idx, size_bytes);
            meta.set_modified(idx, modified_ts);
        } else if size_bytes != 0 || modified_ts != 0 {
            self.ensure_meta();
            if let Some(meta) = &mut self.meta {
                meta.set_size(idx, size_bytes);
                meta.set_modified(idx, modified_ts);
            }
        }
    }

    fn remove_dir_subtree(&mut self, root_dir_id: u32) {
        let dir_count = self.dirs.len();
        let mut removed = vec![false; dir_count];
        let root_parent = self.dirs[root_dir_id as usize].parent;
        let root_name_off = self.dirs[root_dir_id as usize].name_off;
        let root_name_len = self.dirs[root_dir_id as usize].name_len;
        removed[root_dir_id as usize] = true;

        loop {
            let mut changed = false;
            for (i, dir) in self.dirs.iter().enumerate() {
                if removed[i] || !dir.alive {
                    continue;
                }
                if dir.parent != NO_PARENT
                    && (dir.parent as usize) < dir_count
                    && removed[dir.parent as usize]
                {
                    removed[i] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        for (i, &dead) in removed.iter().enumerate() {
            if dead && self.dirs[i].alive {
                self.dirs[i].alive = false;
                self.alive_dirs -= 1;
            }
        }

        let root_name = slice_str(&self.pool, root_name_off, root_name_len);
        let mut to_kill = Vec::new();
        for idx in 0..self.files.len() {
            if !self.files[idx].is_alive() {
                continue;
            }
            let node_parent = self.files[idx].parent;
            let in_subtree = node_parent != NO_PARENT
                && (node_parent as usize) < dir_count
                && removed[node_parent as usize];
            let is_root_folder_entry = self.files[idx].is_dir()
                && node_parent == root_parent
                && names_equal(
                    slice_str(
                        &self.pool,
                        self.files[idx].name_off,
                        self.files[idx].name_len,
                    ),
                    root_name,
                );
            if in_subtree || is_root_folder_entry {
                to_kill.push(idx);
            }
        }
        for idx in to_kill {
            self.remove_file_by_index(idx);
        }
    }

    /// Reuse a matching tombstone when a USN volume is replayed or after `drop_file_lookup`.
    /// A new file slot per rebuild would cause unbounded growth in the shared arena.
    /// Returns `None` in O(1) on USN compact stores (`maintain_file_lookup == false`);
    /// when `FileLookup` was released by `drop_file_lookup`, falls back to a linear scan.
    pub(crate) fn revive_file_index(
        &mut self,
        parent: u32,
        name: &str,
        is_dir: bool,
    ) -> Option<usize> {
        let index = if let Some(lookup) = self.lookup.as_ref() {
            lookup.candidates(parent, name).find(|&idx| {
                let Some(node) = self.files.get(idx) else {
                    return false;
                };
                node.parent == parent
                    && node.is_dir() == is_dir
                    && names_equal(slice_str(&self.pool, node.name_off, node.name_len), name)
            })
        } else if self.maintain_file_lookup {
            self.files
                .iter()
                .enumerate()
                .find(|(_, node)| {
                    node.parent == parent
                        && node.is_dir() == is_dir
                        && names_equal(slice_str(&self.pool, node.name_off, node.name_len), name)
                })
                .map(|(i, _)| i)
        } else {
            return None;
        }?;
        let old = self.files[index];
        if self.pool_str(old.name_off, old.name_len) != name {
            let (name_off, name_len) = self.intern_file_name_span(parent, name, is_dir);
            let node = &mut self.files[index];
            node.name_off = name_off;
            node.name_len = name_len;
            node.search_letters = crate::search::name_letters(name);
        }
        if !self.files[index].is_alive() {
            self.files[index].set_alive(true);
            self.clear_created_ts(index);
            self.alive_files += 1;
            self.alive_regular_files += usize::from(!is_dir);
        }
        self.bump_revision();
        Some(index)
    }

    pub(crate) fn find_file_index(&self, parent: u32, name: &str, is_dir: bool) -> Option<usize> {
        if self.lookup.is_some() {
            self.matching_indices(parent, name, is_dir)
                .find(|&i| self.files[i].is_alive())
        } else {
            self.files
                .iter()
                .enumerate()
                .find(|(_, node)| {
                    node.is_alive()
                        && node.parent == parent
                        && node.is_dir() == is_dir
                        && names_equal(slice_str(&self.pool, node.name_off, node.name_len), name)
                })
                .map(|(i, _)| i)
        }
    }

    fn matching_indices<'a>(
        &'a self,
        parent: u32,
        name: &'a str,
        is_dir: bool,
    ) -> impl Iterator<Item = usize> + 'a {
        self.lookup
            .iter()
            .flat_map(move |lookup| lookup.candidates(parent, name))
            .filter(move |&idx| {
                let Some(node) = self.files.get(idx) else {
                    return false;
                };
                node.parent == parent
                    && node.is_dir() == is_dir
                    && names_equal(slice_str(&self.pool, node.name_off, node.name_len), name)
            })
    }

    fn ensure_meta(&mut self) {
        if self.meta.is_some() {
            return;
        }
        let mut meta = FileMetaTable::new_empty(self.files.len());
        for (&idx, &ts) in &self.sparse_created {
            let i = idx as usize;
            if i < self.files.len() && ts != 0 {
                meta.set_created(i, ts);
            }
        }
        self.sparse_created.clear();
        self.meta = Some(meta);
    }

    fn clear_created_ts(&mut self, idx: usize) {
        if let Some(meta) = &mut self.meta {
            meta.set_created(idx, 0);
        } else {
            self.sparse_created.remove(&(idx as u32));
        }
    }

    fn intern_file_name_span(&mut self, parent: u32, name: &str, is_dir: bool) -> (u32, u16) {
        if is_dir
            && let Some(did) = self
                .dir_lookup
                .find_child(parent, name, &self.dirs, &self.pool)
            && let Some(dir) = self.dirs.get(did as usize)
            && slice_str(&self.pool, dir.name_off, dir.name_len) == name
        {
            return (dir.name_off, dir.name_len);
        }
        self.intern_raw(name)
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn intern_raw(&mut self, s: &str) -> (u32, u16) {
        let truncated = truncate_utf8_bytes(s, u16::MAX as usize);
        let Ok(off) = u32::try_from(self.pool.len()) else {
            tracing::warn!(
                pool_len = self.pool.len(),
                "string pool offset exceeded u32::MAX; dropping entry text"
            );
            return (0, 0);
        };
        if off.checked_add(truncated.len() as u32).is_none() {
            tracing::warn!(
                pool_len = self.pool.len(),
                text_len = truncated.len(),
                "string pool offset overflowed u32::MAX; dropping entry text"
            );
            return (0, 0);
        }
        self.pool.push_str(truncated);
        (off, truncated.len() as u16)
    }
}

/// Returns `true` if `s` contains any CJK unified ideograph.
pub fn has_cjk(s: &str) -> bool {
    if s.is_ascii() {
        return false;
    }
    s.chars().any(is_cjk_char)
}

#[inline]
pub(crate) fn is_cjk_char(c: char) -> bool {
    matches!(
        c,
        '\u{3007}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2A6DF}'
            | '\u{2A700}'..='\u{2B73F}'
            | '\u{2B740}'..='\u{2B81F}'
            | '\u{2B820}'..='\u{2CEAF}'
            | '\u{2CEB0}'..='\u{2EBEF}'
            | '\u{30000}'..='\u{3134F}'
    )
}

pub(crate) fn build_flags(name: &str, is_hidden: bool, is_system: bool, is_dir: bool) -> u8 {
    let mut flags = 0u8;
    if has_cjk(name) {
        flags |= FLAG_HAS_CJK;
    }
    if is_hidden {
        flags |= FLAG_HIDDEN;
    }
    if is_system {
        flags |= FLAG_SYSTEM;
    }
    if is_dir {
        flags |= FLAG_IS_DIR;
    }
    flags
}

#[inline]
pub(crate) fn file_ext(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => &name[idx + 1..],
        _ => "",
    }
}

fn is_standard_dir_seg_name(name: &str) -> bool {
    if name == "/" || name == "\\" {
        return true;
    }
    if name.is_empty() || name.trim() != name || name.contains('/') {
        return false;
    }
    let b = name.as_bytes();
    for (i, &byte) in b.iter().enumerate() {
        if byte == b'\\' && !(b.len() == 3 && i == 2 && b[1] == b':') {
            return false;
        }
    }
    true
}

fn dir_name_eq(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.len() == b.len()
            && a.bytes().zip(b.bytes()).all(|(x, y)| {
                let cx = if x == b'\\' {
                    b'/'
                } else {
                    x.to_ascii_lowercase()
                };
                let cy = if y == b'\\' {
                    b'/'
                } else {
                    y.to_ascii_lowercase()
                };
                cx == cy
            });
    }
    a.replace('\\', "/").to_lowercase() == b.replace('\\', "/").to_lowercase()
}

pub(crate) fn write_normalized_key_into(raw: &str, out: &mut String) {
    out.clear();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let trimmed = trimmed
        .strip_prefix(r"\\?\")
        .filter(|s| s.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(trimmed);

    let has_unc_prefix = trimmed.starts_with("\\\\") || trimmed.starts_with("//");
    let mut prev_slash = false;
    for (idx, ch) in trimmed.char_indices() {
        let is_sep = ch == '/' || ch == '\\';
        if is_sep {
            if prev_slash && !(has_unc_prefix && idx < 2) {
                continue;
            }
            out.push('/');
            prev_slash = true;
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    let is_drive_root = out.len() == 3 && out.as_bytes()[1] == b':' && out.as_bytes()[2] == b'/';
    if out.len() > 1 && !is_drive_root {
        while out.ends_with('/') {
            out.pop();
        }
    }
    if out.is_ascii() {
        out.make_ascii_lowercase();
    } else {
        let lower = out.to_lowercase();
        out.clear();
        out.push_str(&lower);
    }
}

#[inline]
fn slice_str(pool: &str, off: u32, len: u16) -> &str {
    let start = off as usize;
    let end = start + len as usize;
    &pool[start..end]
}

fn push_pool_span(pool: &mut String, s: &str) -> (u32, u16) {
    let truncated = truncate_utf8_bytes(s, u16::MAX as usize);
    let off = u32::try_from(pool.len()).unwrap_or(0);
    pool.push_str(truncated);
    (off, truncated.len() as u16)
}

#[inline]
fn encode_dir_record(parent: u32, name_off: u32, name_len: u16, flags: u8) -> [u8; 11] {
    let mut rec = [0u8; 11];
    rec[0..4].copy_from_slice(&parent.to_le_bytes());
    rec[4..8].copy_from_slice(&name_off.to_le_bytes());
    rec[8..10].copy_from_slice(&name_len.to_le_bytes());
    rec[10] = flags;
    rec
}

#[inline]
fn le_u16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

#[inline]
fn le_u32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

#[inline]
fn le_u64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([
        b[i],
        b[i + 1],
        b[i + 2],
        b[i + 3],
        b[i + 4],
        b[i + 5],
        b[i + 6],
        b[i + 7],
    ])
}

#[inline]
fn le_i64(b: &[u8], i: usize) -> i64 {
    i64::from_le_bytes([
        b[i],
        b[i + 1],
        b[i + 2],
        b[i + 3],
        b[i + 4],
        b[i + 5],
        b[i + 6],
        b[i + 7],
    ])
}

fn validate_span(pool: &str, off: u32, len: u16) -> Result<()> {
    let start = off as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or_else(|| NianovaError::InvalidInput("snapshot string span overflow".into()))?;
    if end > pool.len() || !pool.is_char_boundary(start) || !pool.is_char_boundary(end) {
        return Err(NianovaError::InvalidInput(
            "snapshot string span out of bounds or misaligned UTF-8".into(),
        ));
    }
    Ok(())
}

fn join_into(out: &mut String, dir_path: &str, name: &str) {
    out.push_str(dir_path);
    append_segment(out, name);
}

pub(crate) fn append_segment(out: &mut String, seg: &str) {
    if !out.ends_with('/') && !out.ends_with('\\') {
        out.push(MAIN_SEPARATOR);
    }
    out.push_str(seg);
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[inline]
fn names_equal(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

#[cfg(test)]
mod phase_m1_arena_tests {
    use super::*;

    fn sample_app(path: &str) -> FileEntry {
        FileEntry {
            id: 0,
            name: path.rsplit(['\\', '/']).next().unwrap_or("app").to_owned(),
            path: path.to_owned(),
            parent_dir: path
                .rsplit_once('\\')
                .map(|(p, _)| p.to_owned())
                .unwrap_or_default(),
            extension: "exe".into(),
            category: FileCategory::App,
            size_bytes: 1024,
            modified_ts: 10,
            is_dir: false,
            is_hidden: false,
            is_system: false,
        }
    }

    #[test]
    fn arena_compact_reduces_bytes_and_preserves_lookup_metadata_and_ids() {
        let mut store = IndexStore::new();
        let root = store.ensure_dir_chain(Path::new(r"C:\ArenaRoot"));
        let mut dir_ids = Vec::new();
        for d in 0..1_100u32 {
            let dir = store.insert_dir(root, &format!("Sub_{d:04}"), false, false);
            store.insert_file(
                root,
                &format!("Sub_{d:04}"),
                "",
                FileCategory::Folder,
                0,
                50,
                false,
                false,
            );
            dir_ids.push(dir);
            for f in 0..2u32 {
                let name = match f {
                    0 if d % 7 == 0 => format!("中文文档_{d}.md"),
                    0 => format!("MiXeD_{d}_{f}.TXT"),
                    _ => format!("plain_{d}_{f}.rs"),
                };
                store.insert_file(
                    dir,
                    &name,
                    "ext",
                    FileCategory::Document,
                    (d * 10 + f) as u64,
                    1_700_000_000 + d as i64,
                    false,
                    false,
                );
                store.set_last_created_ts(Some(1_600_000_000 + d as u64));
            }
        }
        // Remove ~32% of directories and an extra ~9% of files via tombstones.
        for &dir_id in dir_ids.iter().take(350) {
            let path = store.materialize_dir(dir_id);
            store.remove_path(Path::new(&path));
        }
        let mut extra_removed = 0;
        for d in (400..1_100u32).step_by(4) {
            let dir_id = dir_ids[d as usize];
            let p = store.materialize_dir(dir_id);
            store.remove_path(&PathBuf::from(format!(r"{}\MiXeD_{d}_0.TXT", p)));
            extra_removed += 1;
            if extra_removed >= 150 {
                break;
            }
        }
        store.shrink_to_fit();
        assert!(store.dirs.len() > 1_024 && store.files.len() > 2_000);
        let dead_dirs = store.dirs.len() - store.dir_count();
        assert!(dead_dirs * 100 > store.dirs.len() * 30);

        // Capture ground truth of surviving entries before compaction.
        let before_survivors: Vec<(String, u64, i64, u64)> = store
            .files()
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_alive())
            .map(|(i, n)| {
                (
                    store.materialize_path(n.parent, store.pool_str(n.name_off, n.name_len)),
                    store.size_bytes(i),
                    store.modified_ts(i),
                    store.created_ts(i).unwrap_or(0),
                )
            })
            .collect();
        let fc_before = store.file_count();
        let dc_before = store.dir_count();
        let len_before = store.len();
        let next_id_before = store.next_id;
        let bytes_before = store.estimated_bytes();
        assert!(bytes_before > 100_000);

        store.maybe_compact();

        let bytes_after = store.estimated_bytes();
        assert!(
            bytes_after * 4 < bytes_before * 3,
            "expected significant byte drop after compaction: before={bytes_before}, after={bytes_after}"
        );
        assert_eq!(store.files.len(), store.len());
        assert_eq!(store.dirs.len(), store.dir_count());
        assert_eq!(store.file_count(), fc_before);
        assert_eq!(store.dir_count(), dc_before);
        assert_eq!(store.len(), len_before);
        assert_eq!(store.next_id, next_id_before);

        let after_survivors: Vec<(String, u64, i64, u64)> = store
            .files()
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_alive())
            .map(|(i, n)| {
                (
                    store.materialize_path(n.parent, store.pool_str(n.name_off, n.name_len)),
                    store.size_bytes(i),
                    store.modified_ts(i),
                    store.created_ts(i).unwrap_or(0),
                )
            })
            .collect();
        assert_eq!(after_survivors, before_survivors);

        // Mixed-case ASCII and Chinese lookups via FileLookup still resolve live nodes.
        let mut checked_mixed = 0;
        let mut checked_cjk = 0;
        for n in store.files().iter().filter(|n| n.is_alive() && !n.is_dir()) {
            let name = store.pool_str(n.name_off, n.name_len);
            if name.starts_with("MiXeD_") {
                assert!(
                    store
                        .find_file_index(n.parent, &name.to_ascii_lowercase(), false)
                        .is_some()
                );
                assert!(store.find_file_index(n.parent, name, false).is_some());
                checked_mixed += 1;
            } else if name.starts_with("中文文档_") {
                assert!(store.find_file_index(n.parent, name, false).is_some());
                checked_cjk += 1;
            }
        }
        assert!(checked_mixed > 100 && checked_cjk > 30);

        // next_id remains monotonic for subsequent inserts.
        let id = store.insert_file(
            root,
            "brand_new_after_compact.txt",
            "txt",
            FileCategory::Document,
            1,
            2,
            false,
            false,
        );
        assert!(id >= next_id_before);
        store.compact_in_place();
        assert_eq!(store.file_count(), fc_before + 1);
    }

    #[test]
    fn arena_clear_releases_capacity_and_reinserts_cleanly() {
        let mut store = IndexStore::new();
        let root = store.ensure_dir_chain(Path::new(r"C:\ClearRoot\deep\nested\directory\path"));
        for i in 0..3_000u32 {
            store.insert_file(
                root,
                &format!("file_with_long_name_{i:05}.document.txt"),
                "txt",
                FileCategory::Document,
                i as u64,
                123,
                false,
                false,
            );
        }
        store.shrink_to_fit();
        assert!(store.estimated_bytes() > 200_000);

        store.clear();
        assert!(store.is_empty());
        assert_eq!(store.file_count(), 0);
        assert_eq!(store.dir_count(), 0);
        assert_eq!(store.len(), 0);
        assert_eq!(store.next_id, 1);
        assert!(store.explicit_root_keys.is_empty());
        assert!(store.dirs.is_empty());
        assert!(
            store.estimated_bytes() < 512,
            "unexpected residual bytes: {}",
            store.estimated_bytes()
        );

        let r2 = store.insert_dir(NO_PARENT, "FreshDir", false, false);
        store.insert_file(
            r2,
            "HelloWorld.TXT",
            "txt",
            FileCategory::Document,
            42,
            99,
            false,
            false,
        );
        assert!(store.find_file_index(r2, "HelloWorld.TXT", false).is_some());
        assert!(store.find_file_index(r2, "helloworld.txt", false).is_some());
    }

    #[test]
    fn arena_absorb_from_preserves_tombstone_merge_and_multi_volume_explicit_roots() {
        let mut dest = IndexStore::new();
        let a_dir = dest.ensure_dir_chain(Path::new(r"D:\VolA"));
        dest.insert_file(
            a_dir,
            "same.txt",
            "txt",
            FileCategory::Document,
            1,
            10,
            false,
            false,
        );
        let dead_idx = dest.files.len() - 1;
        assert!(dest.files[dead_idx].is_alive());
        dest.remove_path(Path::new(r"D:\VolA\same.txt"));
        dest.add_explicit_root(Path::new(r"D:\VolA"));
        dest.replace_apps(vec![sample_app(r"C:\Apps\Keep.exe")]);

        let mut other = IndexStore::new();
        let b_root = other.ensure_dir_chain(Path::new(r"E:\VolB"));
        other.insert_file(
            b_root,
            "b_only.txt",
            "txt",
            FileCategory::Document,
            2,
            20,
            false,
            false,
        );
        let a2 = other.ensure_dir_chain(Path::new(r"D:\VolA"));
        other.insert_file(
            a2,
            "same.txt",
            "txt",
            FileCategory::Document,
            99,
            200,
            false,
            false,
        );
        other.add_explicit_root(Path::new(r"E:\VolB"));

        dest.absorb_from(&other);

        let a_parent = dest.ensure_dir_chain(Path::new(r"D:\VolA"));
        let alive_same: Vec<usize> = dest
            .matching_indices(a_parent, "same.txt", false)
            .filter(|&i| dest.files[i].is_alive())
            .collect();
        assert_eq!(alive_same.len(), 1);
        assert_eq!(dest.size_bytes(alive_same[0]), 99);
        assert!(
            dest.explicit_root_keys
                .contains(&normalize_path_for_match(Path::new(r"D:\VolA")))
        );
        assert!(
            dest.explicit_root_keys
                .contains(&normalize_path_for_match(Path::new(r"E:\VolB")))
        );
        assert_eq!(dest.apps_slice().len(), 1);
        let all_files = dest.materialize_entry(alive_same[0]);
        assert_eq!(all_files.path, r"D:\VolA\same.txt");

        // replace_preserving_apps keeps launcher apps and advances next_id past app IDs.
        let mut fresh = IndexStore::new();
        let f_dir = fresh.insert_dir(NO_PARENT, "Fresh", false, false);
        fresh.insert_file(
            f_dir,
            "new.txt",
            "txt",
            FileCategory::Document,
            5,
            5,
            false,
            false,
        );
        let max_app_id = dest
            .apps_slice()
            .iter()
            .filter_map(|a| a.file().map(|e| e.id))
            .max()
            .unwrap_or(0);
        dest.replace_preserving_apps(fresh);
        assert_eq!(dest.apps_slice().len(), 1);
        assert!(dest.next_id > max_app_id);
        assert_eq!(dest.file_count(), 1);
    }

    #[test]
    fn arena_absorb_from_does_not_duplicate_already_alive_file() {
        let mut dest = IndexStore::new();
        let p = dest.ensure_dir_chain(Path::new(r"D:\Shared"));
        dest.insert_file(
            p,
            "dup.txt",
            "txt",
            FileCategory::Document,
            1,
            1,
            false,
            false,
        );

        let mut other = IndexStore::new();
        let p2 = other.ensure_dir_chain(Path::new(r"D:\Shared"));
        other.insert_file(
            p2,
            "dup.txt",
            "txt",
            FileCategory::Document,
            2,
            2,
            false,
            false,
        );

        dest.absorb_from(&other);
        let alive: Vec<usize> = dest
            .matching_indices(p, "dup.txt", false)
            .filter(|&i| dest.files[i].is_alive())
            .collect();
        assert_eq!(
            alive.len(),
            1,
            "absorb_from created duplicate alive file entries for dup.txt"
        );
    }

    #[test]
    fn arena_absorb_from_created_ts_and_dedup_edges() {
        let mut dest = IndexStore::new();
        let p = dest.ensure_dir_chain(Path::new(r"D:\Shared"));
        dest.insert_file(
            p,
            "keep_created.txt",
            "txt",
            FileCategory::Document,
            10,
            100,
            false,
            false,
        );
        let keep_idx = dest.find_file_index(p, "keep_created.txt", false).unwrap();
        dest.set_created_ts(keep_idx, Some(111_111));

        dest.insert_file(
            p,
            "override_created.txt",
            "txt",
            FileCategory::Document,
            10,
            100,
            false,
            false,
        );
        let over_idx = dest
            .find_file_index(p, "override_created.txt", false)
            .unwrap();
        dest.set_created_ts(over_idx, Some(222_222));

        let mut other = IndexStore::new();
        let p2 = other.ensure_dir_chain(Path::new(r"D:\Shared"));
        // Same path with created_ts == 0: must NOT wipe dest's existing non-zero created_ts.
        other.insert_file(
            p2,
            "keep_created.txt",
            "txt",
            FileCategory::Document,
            20,
            200,
            false,
            false,
        );
        // Same path with new non-zero created_ts: updates and dedups.
        other.insert_file(
            p2,
            "override_created.txt",
            "txt",
            FileCategory::Document,
            20,
            200,
            false,
            false,
        );
        let over_other = other
            .find_file_index(p2, "override_created.txt", false)
            .unwrap();
        other.set_created_ts(over_other, Some(333_333));
        // Brand-new entry from other with non-zero created_ts: must be carried over on insert.
        other.insert_file(
            p2,
            "brand_new_created.txt",
            "txt",
            FileCategory::Document,
            30,
            300,
            false,
            false,
        );
        let new_other = other
            .find_file_index(p2, "brand_new_created.txt", false)
            .unwrap();
        other.set_created_ts(new_other, Some(444_444));
        other.insert_file(
            p2,
            "revive_me.txt",
            "txt",
            FileCategory::Document,
            55,
            500,
            false,
            false,
        );
        let rev_other = other.find_file_index(p2, "revive_me.txt", false).unwrap();
        other.set_created_ts(rev_other, Some(555_555));

        dest.absorb_from(&other);

        let alive_files: Vec<usize> = dest
            .files()
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_alive() && !n.is_dir())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            alive_files.len(),
            4,
            "absorb_from must not duplicate existing files"
        );
        assert_eq!(dest.file_count(), 4);

        let ki = dest.find_file_index(p, "keep_created.txt", false).unwrap();
        assert_eq!(
            dest.created_ts(ki),
            Some(111_111),
            "existing non-zero created_ts must survive merge when other has 0"
        );
        assert_eq!(dest.size_bytes(ki), 20);
        assert_eq!(dest.modified_ts(ki), 200);

        let oi = dest
            .find_file_index(p, "override_created.txt", false)
            .unwrap();
        assert_eq!(
            dest.created_ts(oi),
            Some(333_333),
            "incoming non-zero created_ts should update merged entry"
        );
        assert_eq!(dest.size_bytes(oi), 20);

        let ni = dest
            .find_file_index(p, "brand_new_created.txt", false)
            .unwrap();
        assert_eq!(
            dest.created_ts(ni),
            Some(444_444),
            "newly inserted entry must inherit non-zero created_ts"
        );

        // Tombstoned entry in dest with non-zero created_ts revived by other.
        dest.insert_file(
            p,
            "revive_me.txt",
            "txt",
            FileCategory::Document,
            1,
            1,
            false,
            false,
        );
        let ri = dest.find_file_index(p, "revive_me.txt", false).unwrap();
        dest.set_created_ts(ri, Some(777_777));
        dest.remove_path(Path::new(r"D:\Shared\revive_me.txt"));
        dest.absorb_from(&other);
        let ri_after = dest.find_file_index(p, "revive_me.txt", false).unwrap();
        assert!(dest.files()[ri_after].is_alive());
        assert_eq!(
            dest.size_bytes(ri_after),
            55,
            "revive should update metadata from other"
        );
        assert_eq!(dest.created_ts(ri_after), Some(555_555));
    }
}

#[cfg(test)]
mod phase_m2_edge_probe_tests {
    use super::*;

    #[test]
    fn m2_1_nonstandard_root_insert_does_not_rename_existing_hierarchy_node() {
        let mut store = IndexStore::new();
        let work_id = store.ensure_dir_chain(Path::new(r"D:\Work"));
        let docs_id = store.ensure_dir_chain(Path::new(r"D:\Work\Docs"));
        assert_ne!(work_id, docs_id);

        let root_seg_id = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        let root_seg_id2 = store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        assert_eq!(
            root_seg_id, root_seg_id2,
            "repeated insert_dir must deduplicate"
        );
        assert_eq!(
            store.pool_str(
                store.dirs[work_id as usize].name_off,
                store.dirs[work_id as usize].name_len
            ),
            "Work",
            "existing Work DirNode segment name must not be overwritten with full path"
        );
        assert_eq!(store.materialize_dir(docs_id), r"D:\Work\Docs");
    }
}

#[cfg(test)]
mod phase_m2_arena_tests {
    use super::*;
    use crate::snapshot::{SnapshotLoadStatus, read_snapshot_stream, write_snapshot_stream};

    fn assert_no_duplicate_alive_dir_keys(store: &IndexStore) {
        let mut seen = std::collections::HashSet::new();
        for (idx, d) in store.dirs.iter().enumerate() {
            if !d.alive {
                continue;
            }
            let key = normalize_dir_key(&store.materialize_dir(idx as u32));
            assert!(seen.insert(key.clone()), "duplicate alive dir key {key}");
        }
    }

    #[test]
    fn m2_1_dir_child_lookup_edge_cases_and_revival() {
        let mut store = IndexStore::new();
        let d1 = store.ensure_dir_chain(Path::new(r"D:\"));
        let d2 = store.ensure_dir_chain(Path::new("d:/"));
        assert_eq!(d1, d2, "D:\\ and d:/ must resolve to same dir id");
        assert_eq!(store.dir_count(), 1);

        let w1 = store.ensure_dir_chain(Path::new(r"D:\Work\Docs"));
        let w2 = store.ensure_dir_chain(Path::new("d:/work/docs///"));
        let w3 = store.ensure_dir_chain(Path::new(r"d:\WORK\//DoCs\\"));
        assert_eq!(w1, w2);
        assert_eq!(w1, w3);
        assert!(store.dir_id_by_path("d:/work/docs").is_some());
        assert_eq!(store.dir_id_by_path("D:\\WORK\\DOCS\\"), Some(w1));
        assert!(store.dir_id_by_path("d:/work/missing").is_none());

        let mix = store.ensure_dir_chain(Path::new(r"E:\Alpha\beta/Gamma"));
        let mix2 = store.ensure_dir_chain(Path::new("e:/ALPHA/BETA//gamma/"));
        assert_eq!(mix, mix2);
        assert_eq!(store.dir_id_by_path("e:/alpha/beta/gamma"), Some(mix));

        let cn1 = store.ensure_dir_chain(Path::new(r"D:\中文目录\子项"));
        let cn2 = store.ensure_dir_chain(Path::new("d:/中文目录/子项"));
        let cn3 = store.ensure_dir_chain(Path::new(r"D:\中文目录2\子项"));
        assert_eq!(cn1, cn2);
        assert_ne!(cn1, cn3);
        assert_eq!(store.dir_id_by_path("d:/中文目录/子项"), Some(cn1));

        let mut ns_store = IndexStore::new();
        let ns1 = ns_store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        let ns2 = ns_store.insert_dir(NO_PARENT, r"D:\Work", false, false);
        assert_eq!(ns1, ns2);
        assert_eq!(ns_store.dir_count(), 1);
        assert_eq!(ns_store.dir_id_by_path("d:/work"), Some(ns1));
        ns_store.remove_path(Path::new(r"D:\Work"));
        assert!(!ns_store.dirs[ns1 as usize].alive);
        let revived = ns_store.ensure_dir_chain(Path::new(r"D:\Work"));
        assert!(ns_store.dirs[revived as usize].alive);
        assert_eq!(ns_store.dir_id_by_path("d:/work"), Some(revived));
        assert_no_duplicate_alive_dir_keys(&ns_store);

        let file_idx = store.insert_file_returning_index(
            w1,
            "note.txt",
            "txt",
            FileCategory::Document,
            0,
            0,
            false,
            false,
        );
        store.remove_path(Path::new(r"D:\work\docs"));
        assert!(
            !store.is_file_alive(file_idx),
            "subtree files must die with dir"
        );
        assert!(!store.dirs[w1 as usize].alive);
        let w1_rev = store.ensure_dir_chain(Path::new(r"D:\Work\Docs"));
        assert!(store.dirs[w1_rev as usize].alive);
        assert!(store.dirs[store.dirs[w1_rev as usize].parent as usize].alive);
        assert_eq!(store.dir_id_by_path("d:/work/docs"), Some(w1_rev));
        let f1 = store.insert_file_returning_index(
            w1_rev,
            "note.txt",
            "txt",
            FileCategory::Document,
            0,
            0,
            false,
            false,
        );
        let f2 = store.upsert_file_returning_index(
            w1_rev,
            "note.txt",
            "txt",
            FileCategory::Document,
            5,
            6,
            false,
            false,
            None,
        );
        assert_eq!(f1, f2);
        assert_no_duplicate_alive_dir_keys(&store);
        assert_no_duplicate_alive_dir_keys(&ns_store);
    }

    #[test]
    fn m2_2_file_node_is_16b_and_sparse_created_lazy_meta() {
        assert_eq!(std::mem::size_of::<FileNode>(), 16);
        let mut usn_store = IndexStore::new();
        let parent = usn_store.insert_dir(NO_PARENT, "D:\\", false, false);
        for i in 0..20_000 {
            let name = format!("file_{i:05}.dat");
            usn_store.insert_file_returning_index(
                parent,
                &name,
                "dat",
                FileCategory::Other,
                0,
                0,
                false,
                false,
            );
        }
        assert!(
            usn_store.meta.is_none(),
            "zero size/mtime must not allocate FileMetaTable"
        );
        assert_eq!(usn_store.sparse_created.len(), 0);
        usn_store.shrink_to_fit();
        let pure_usn_bytes = usn_store.estimated_bytes();
        assert!(pure_usn_bytes * 50 < 55 * 1024 * 1024);

        for i in 0..20_000usize {
            usn_store.set_created_ts(i, Some(1_700_000_000 + i as u64));
        }
        assert!(
            usn_store.meta.is_none(),
            "sparse created_ts must not allocate FileMetaTable"
        );
        assert_eq!(usn_store.created_ts(12_345), Some(1_700_012_345));

        usn_store.update_file_node(7, "dat", FileCategory::Other, 42, 99, false, false);
        assert!(usn_store.meta.is_some());
        assert!(usn_store.sparse_created.is_empty());
        assert_eq!(usn_store.created_ts(12_345), Some(1_700_012_345));
        assert_eq!(usn_store.size_bytes(7), 42);
        assert_eq!(usn_store.modified_ts(7), 99);

        let mut dir_store = IndexStore::new();
        let dparent = dir_store.insert_dir(NO_PARENT, "D:\\", false, false);
        for i in 0..20_000 {
            let name = format!("entry_{i:05}.rs");
            dir_store.insert_file_returning_index(
                dparent,
                &name,
                "rs",
                FileCategory::Code,
                1024 + i as u64,
                1_700_000_000,
                false,
                false,
            );
        }
        assert!(dir_store.meta.is_some());
        dir_store.shrink_to_fit();
        assert!(dir_store.estimated_bytes() * 50 < 70 * 1024 * 1024);
    }

    fn sample_extreme_rows() -> Vec<(String, u64, i64, Option<u64>)> {
        vec![
            (
                "exact4g.bin".into(),
                u64::from(u32::MAX),
                i64::from(u32::MAX),
                Some(u64::from(u32::MAX)),
            ),
            (
                "over4g.bin".into(),
                u64::from(u32::MAX) + 12_345,
                -100,
                Some(u64::from(u32::MAX) + 777),
            ),
            (
                "under4g.bin".into(),
                u64::from(u32::MAX) - 1,
                i64::from(u32::MAX) - 1,
                Some(u64::from(u32::MAX) - 1),
            ),
            (
                "neg_large.bin".into(),
                5_000_000_000,
                i64::from(u32::MAX) + 86_400,
                Some(u64::MAX),
            ),
            (
                "huge.bin".into(),
                u64::MAX,
                i64::MIN + 123,
                Some(9_999_999_999_999),
            ),
            (
                "zerometa_late.bin".into(),
                0,
                0,
                Some(u64::from(u32::MAX) + 55),
            ),
            ("plain.txt".into(), 123, 1_700_000_000, None),
        ]
    }

    fn check_rows(store: &IndexStore, root_dir: &str) {
        for (name, size, mtime, created) in sample_extreme_rows() {
            let idx = store
                .files()
                .iter()
                .enumerate()
                .find(|(_i, f)| {
                    f.is_alive()
                        && !f.is_dir()
                        && store.pool_str(f.name_off, f.name_len) == name
                        && store
                            .materialize_dir(f.parent)
                            .eq_ignore_ascii_case(root_dir)
                })
                .map(|(i, _)| i)
                .unwrap_or_else(|| panic!("missing {name} under {root_dir}"));
            assert_eq!(store.size_bytes(idx), size, "size for {name}");
            assert_eq!(store.modified_ts(idx), mtime, "mtime for {name}");
            assert_eq!(
                store.created_ts(idx),
                created.filter(|t| *t != 0),
                "created for {name}"
            );
            let entry = store.materialize_entry(idx);
            assert_eq!(entry.size_bytes, size);
            assert_eq!(entry.modified_ts, mtime);
            assert!(
                entry
                    .path
                    .replace('/', "\\")
                    .eq_ignore_ascii_case(&format!("{root_dir}\\{name}"))
            );
        }
    }

    #[test]
    fn m2_2_extreme_metadata_survives_compact_absorb_and_snapshot_v3() {
        let mut store = IndexStore::new();
        store.insert_dir(NO_PARENT, "D:\\data", false, false);
        store.set_explicit_roots(&[PathBuf::from(r"D:\data")]);
        for (name, size, mtime, created) in sample_extreme_rows() {
            let ext = file_ext(&name);
            let cat = FileCategory::from_extension(ext, false);
            store.upsert_entry_with_created(
                &FileEntry {
                    id: 0,
                    name: name.clone(),
                    path: format!(r"D:\data\{name}"),
                    parent_dir: r"D:\data".into(),
                    extension: ext.to_owned(),
                    category: cat,
                    size_bytes: size,
                    modified_ts: mtime,
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
                created,
            );
        }
        check_rows(&store, r"D:\data");

        for i in 0..20 {
            store.insert_file_returning_index(
                0,
                &format!("dead_{i}.tmp"),
                "tmp",
                FileCategory::Other,
                10,
                20,
                false,
                false,
            );
        }
        let dead_indices: Vec<usize> = (0..store.files().len())
            .filter(|&i| {
                let f = &store.files()[i];
                store.pool_str(f.name_off, f.name_len).starts_with("dead_")
            })
            .collect();
        for i in dead_indices {
            store.remove_file_by_index(i);
        }
        let remap = store.compact_in_place_with_remap();
        assert_eq!(remap.len(), 27);
        for &r in remap.iter().filter(|&&r| r != u32::MAX) {
            assert!(store.is_file_alive(r as usize));
        }
        check_rows(&store, r"D:\data");

        let mut combined = IndexStore::new();
        combined.insert_file_returning_index(
            NO_PARENT,
            "existing.txt",
            "txt",
            FileCategory::Document,
            7,
            8,
            false,
            false,
        );
        let absorb_remap = combined.absorb_from_with_remap(&store);
        assert_eq!(absorb_remap.len(), store.files().len());
        for (old_idx, &mapped) in absorb_remap.iter().enumerate() {
            if store.is_file_alive(old_idx) {
                assert_ne!(mapped, u32::MAX);
                assert!(combined.is_file_alive(mapped as usize));
            }
        }
        check_rows(&combined, r"D:\data");

        let roots = vec![PathBuf::from(r"D:\data")];
        let cfg = crate::ExclusionConfig::default();
        let hash = crate::snapshot::exclusion_config_hash(&cfg);
        let mut bytes = Vec::new();
        assert!(
            write_snapshot_stream(
                &mut bytes,
                &combined,
                1_700_000_000,
                &roots,
                hash,
                &["vol1".into()]
            )
            .unwrap(),
            "snapshot fits"
        );
        assert_eq!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            crate::snapshot::SNAPSHOT_VERSION,
            "SNAPSHOT_VERSION must be v4"
        );
        let mut loaded = IndexStore::new();
        let status = read_snapshot_stream(&bytes[..], &mut loaded, &roots, &cfg, &["vol1".into()]);
        assert!(matches!(status, SnapshotLoadStatus::Loaded { .. }));
        check_rows(&loaded, r"D:\data");
    }

    #[test]
    fn m2_2_folder_entries_share_dir_name_span_in_pool() {
        let mut store = IndexStore::new();
        let root = store.insert_dir(NO_PARENT, "D:\\", false, false);
        for i in 0..500 {
            let name = format!("目录Folder_{i}");
            let did = store.insert_dir(root, &name, false, false);
            assert_eq!(
                store.pool_str(
                    store.dirs[did as usize].name_off,
                    store.dirs[did as usize].name_len
                ),
                name
            );
        }
        let pool_before_folder_entries = store.pool.len();

        for i in 0..500 {
            let name = format!("目录Folder_{i}");
            store.insert_file_returning_index(
                root,
                &name,
                "",
                FileCategory::Folder,
                0,
                0,
                false,
                false,
            );
        }
        assert_eq!(
            store.pool.len(),
            pool_before_folder_entries,
            "Folder entries duplicated directory names in pool ({} extra bytes)",
            store.pool.len() - pool_before_folder_entries
        );
        assert!(
            store.meta.is_none(),
            "zero-metadata Folder entries must not allocate meta"
        );

        let entry = FileEntry {
            id: 0,
            name: "目录Folder_0".into(),
            path: r"D:\目录Folder_0".into(),
            parent_dir: r"D:\".into(),
            extension: String::new(),
            category: FileCategory::Folder,
            size_bytes: 0,
            modified_ts: 0,
            is_dir: true,
            is_hidden: false,
            is_system: false,
        };
        store.upsert_entry(&entry);
        let p1 = store.pool.len();
        store.upsert_entry(&entry);
        assert_eq!(store.pool.len(), p1);
    }
}
