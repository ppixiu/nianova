//! Compact parent-id arena storing indexed directories, files, and app entries.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use nianlai_ext_sdk::{FileCategory, FileEntry, NianlaiError, Result};
use serde::{Deserialize, Serialize};

use crate::exclusion::{ExclusionMatcher, normalize_dir_key, normalize_path_for_match};
use crate::snapshot::{
    DirNodeSnap, FileNodeSnap, IndexStoreSnapshot, category_from_u8, category_to_u8,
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

/// Compact file (or folder) entry referencing segments inside [`IndexStore`]'s string pool.
#[derive(Clone, Copy, Debug)]
pub struct FileNode {
    pub id: u64,
    /// Necessary ASCII letters for literal, fuzzy and all supported pinyin readings.
    pub(crate) search_letters: u32,
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub ext_off: u32,
    pub ext_len: u16,
    pub category: FileCategory,
    pub size_bytes: u64,
    pub modified_ts: i64,
    pub(crate) created_ts: u64,
    pub flags: u8,
    pub alive: bool,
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
        #[cfg(windows)]
        let name = name.to_lowercase();
        self.hash.hash_one((parent, name)) as usize & (self.heads.len() - 1)
    }

    fn rebuild(&mut self, files: &[FileNode], pool: &str) {
        self.heads = vec![NO_PARENT; files.len().max(16).next_power_of_two()];
        self.next = Vec::with_capacity(self.heads.len());
        for file in files {
            self.push(file, pool);
        }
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
            cur = self.next[idx];
            Some(idx)
        })
    }
}

/// Compact parent-id arena holding indexed directories, files, and launcher apps.
pub struct IndexStore {
    pool: String,
    dirs: Vec<DirNode>,
    files: Vec<FileNode>,
    lookup: FileLookup,
    dir_map: HashMap<String, u32>,
    explicit_root_keys: HashSet<String>,
    ext_intern: HashMap<String, (u32, u16)>,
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
    /// Creates an empty index store.
    pub fn new() -> Self {
        Self {
            pool: String::new(),
            dirs: Vec::new(),
            files: Vec::new(),
            lookup: FileLookup::default(),
            dir_map: HashMap::new(),
            explicit_root_keys: HashSet::new(),
            ext_intern: HashMap::new(),
            apps: Vec::new(),
            next_id: 1,
            alive_dirs: 0,
            alive_files: 0,
            alive_regular_files: 0,
        }
    }

    /// Removes all directories, files, and apps from the store.
    pub fn clear(&mut self) {
        self.pool.clear();
        self.dirs.clear();
        self.files.clear();
        self.lookup = FileLookup::default();
        self.dir_map.clear();
        self.explicit_root_keys.clear();
        self.ext_intern.clear();
        self.apps.clear();
        self.next_id = 1;
        self.alive_dirs = 0;
        self.alive_files = 0;
        self.alive_regular_files = 0;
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
        let full_path = self.materialize_path(parent, name);
        let key = normalize_dir_key(&full_path);
        let flags = build_flags(name, is_hidden, is_system, true);

        if let Some(&existing_id) = self.dir_map.get(&key) {
            let old = self.dirs[existing_id as usize];
            if self.pool_str(old.name_off, old.name_len) != name {
                let replacement = self.intern_raw(name);
                let node = &mut self.dirs[existing_id as usize];
                (node.name_off, node.name_len) = replacement;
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
        self.dir_map.insert(key, id);
        self.alive_dirs += 1;
        id
    }

    /// Inserts a file (or folder if `category == FileCategory::Folder`) node and returns its ID.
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
        let is_dir = category == FileCategory::Folder;
        let (name_off, name_len) = self.intern_raw(name);
        let (ext_off, ext_len) = self.intern_ext(ext);
        let flags = build_flags(name, is_hidden, is_system, is_dir);
        self.files.push(FileNode {
            id,
            search_letters: crate::search::name_letters(name),
            parent,
            name_off,
            name_len,
            ext_off,
            ext_len,
            category,
            size_bytes,
            modified_ts,
            created_ts: 0,
            flags,
            alive: true,
        });
        if self.files.len() > self.lookup.heads.len() {
            self.lookup.rebuild(&self.files, &self.pool);
        } else {
            self.lookup
                .push(&self.files[self.files.len() - 1], &self.pool);
        }
        self.alive_files += 1;
        self.alive_regular_files += usize::from(!is_dir);
        id
    }

    /// Inserts or updates a file or directory entry by path.
    pub fn upsert_entry(&mut self, entry: &FileEntry) {
        self.upsert_entry_with_created(entry, None);
    }

    pub fn created_ts(&self, file_idx: usize) -> Option<u64> {
        self.files
            .get(file_idx)
            .filter(|file| file.alive && file.created_ts != 0)
            .map(|file| file.created_ts)
    }

    pub(crate) fn set_created_ts(&mut self, file_idx: usize, created: Option<u64>) {
        if let Some(ts) = created {
            self.files[file_idx].created_ts = ts;
        }
    }

    pub(crate) fn set_last_created_ts(&mut self, created: Option<u64>) {
        self.set_created_ts(self.files.len() - 1, created);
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

        let flags = build_flags(&entry.name, entry.is_hidden, entry.is_system, entry.is_dir);
        let ext = if entry.is_dir {
            ""
        } else {
            entry.extension.as_str()
        };
        let category = if entry.is_dir {
            FileCategory::Folder
        } else {
            entry.category
        };

        if let Some(idx) = self.revive_file_index(parent_id, &entry.name, entry.is_dir) {
            let (ext_off, ext_len) = self.intern_ext(ext);
            let node = &mut self.files[idx];
            node.ext_off = ext_off;
            node.ext_len = ext_len;
            node.category = category;
            node.size_bytes = entry.size_bytes;
            node.modified_ts = entry.modified_ts;
            node.flags = flags;
            self.set_created_ts(idx, created_ts);
            return;
        }

        self.insert_file(
            parent_id,
            &entry.name,
            ext,
            category,
            entry.size_bytes,
            entry.modified_ts,
            entry.is_hidden,
            entry.is_system,
        );
        self.set_last_created_ts(created_ts);
    }

    /// Marks the file or directory subtree at `path` as dead.
    pub fn remove_path(&mut self, path: &Path) {
        let key = normalize_path_for_match(path);
        if let Some(&dir_id) = self.dir_map.get(&key)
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
                match self.dir_map.get(&pkey) {
                    Some(&id) => id,
                    None => return,
                }
            }
            _ => NO_PARENT,
        };

        for idx in self.lookup.candidates(parent_id, &name) {
            let node = &mut self.files[idx];
            if node.alive
                && node.parent == parent_id
                && names_equal(
                    slice_str(&self.pool, node.name_off, node.name_len),
                    name.as_ref(),
                )
            {
                node.alive = false;
                self.alive_files -= 1;
                self.alive_regular_files -= usize::from(node.flags & FLAG_IS_DIR == 0);
            }
        }
    }

    /// Prunes all indexed entries matching `matcher` in memory without scanning disk.
    ///
    /// Returns the number of alive file/folder entries removed.
    pub fn prune(&mut self, matcher: &ExclusionMatcher) -> usize {
        let dir_count = self.dirs.len();
        // The directory arena also stores synthetic ancestors for path reconstruction.
        // Apply user/system protections there but let an explicit root override dev presets.
        let mut root_chain = vec![false; dir_count];
        for root in &self.explicit_root_keys {
            if let Some(&id) = self.dir_map.get(root) {
                let mut cur = id;
                while cur != NO_PARENT && !root_chain[cur as usize] {
                    root_chain[cur as usize] = true;
                    cur = self.dirs[cur as usize].parent;
                }
            }
        }
        let mut dir_excluded = vec![false; dir_count];
        let mut dir_paths: Vec<Option<String>> = vec![None; dir_count];

        for i in 0..dir_count {
            let dir = self.dirs[i];
            if !dir.alive {
                continue;
            }
            let name = slice_str(&self.pool, dir.name_off, dir.name_len);
            let full = self.materialize_dir(i as u32);
            let is_hidden = (dir.flags & FLAG_HIDDEN) != 0;
            let is_system = (dir.flags & FLAG_SYSTEM) != 0;
            let is_root = dir.parent == NO_PARENT || root_chain[i];
            let excluded = if is_root {
                matcher.should_exclude_root_dir(Path::new(&full), name)
            } else {
                matcher.should_exclude_child_dir(Path::new(&full), name, is_hidden, is_system)
            };
            if excluded {
                dir_excluded[i] = true;
            } else {
                dir_paths[i] = Some(full);
            }
        }

        // Propagate exclusion from parents to descendants (handles revived slots out of order).
        loop {
            let mut changed = false;
            for i in 0..dir_count {
                if dir_excluded[i] || !self.dirs[i].alive {
                    continue;
                }
                let p = self.dirs[i].parent;
                if p != NO_PARENT && dir_excluded[p as usize] {
                    dir_excluded[i] = true;
                    dir_paths[i] = None;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        for (i, &excluded) in dir_excluded.iter().enumerate() {
            if excluded && self.dirs[i].alive {
                self.dirs[i].alive = false;
                self.alive_dirs -= 1;
            }
        }

        let mut pruned_files = 0usize;
        let mut scratch = String::new();
        for node in &mut self.files {
            if !node.alive {
                continue;
            }
            let excluded = if node.parent != NO_PARENT && dir_excluded[node.parent as usize] {
                true
            } else {
                let name = slice_str(&self.pool, node.name_off, node.name_len);
                let is_dir = (node.flags & FLAG_IS_DIR) != 0;
                let is_hidden = (node.flags & FLAG_HIDDEN) != 0;
                let is_system = (node.flags & FLAG_SYSTEM) != 0;

                scratch.clear();
                if node.parent != NO_PARENT
                    && let Some(dir_path) = dir_paths[node.parent as usize].as_deref()
                {
                    join_into(&mut scratch, dir_path, name);
                } else {
                    scratch.push_str(name);
                }
                let full_path = Path::new(&scratch);
                if is_dir {
                    let is_root = node.parent == NO_PARENT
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
                    let ext = slice_str(&self.pool, node.ext_off, node.ext_len);
                    matcher.should_exclude_leaf_file(
                        full_path,
                        name,
                        ext,
                        node.size_bytes,
                        is_hidden,
                        is_system,
                    )
                }
            };

            if excluded {
                node.alive = false;
                self.alive_files -= 1;
                self.alive_regular_files -= usize::from(node.flags & FLAG_IS_DIR == 0);
                pruned_files += 1;
            }
        }

        pruned_files
    }

    /// Materializes a [`FileEntry`] for the file node at `idx`.
    pub fn materialize_entry(&self, idx: usize) -> FileEntry {
        let node = self.files[idx];
        let name = self.pool_str(node.name_off, node.name_len).to_owned();
        let ext = self.pool_str(node.ext_off, node.ext_len).to_owned();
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
            id: node.id,
            name,
            path,
            parent_dir,
            extension: ext,
            category: node.category,
            size_bytes: node.size_bytes,
            modified_ts: node.modified_ts,
            is_dir: (node.flags & FLAG_IS_DIR) != 0,
            is_hidden: (node.flags & FLAG_HIDDEN) != 0,
            is_system: (node.flags & FLAG_SYSTEM) != 0,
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
            let dir = &self.dirs[cur as usize];
            segments.push(self.pool_str(dir.name_off, dir.name_len));
            cur = dir.parent;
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
        use crate::engine::{is_same_or_descendant, normalize_root_key};

        let old_len = self.len();
        let keys: Vec<_> = roots.iter().map(|root| normalize_root_key(root)).collect();
        let covered = |path: &str| keys.iter().any(|key| is_same_or_descendant(path, key));
        let needed =
            |path: &str| covered(path) || keys.iter().any(|key| is_same_or_descendant(key, path));
        let mut covered_dirs = vec![false; self.dirs.len()];
        for (key, &id) in &self.dir_map {
            let dir = &mut self.dirs[id as usize];
            if dir.alive {
                covered_dirs[id as usize] = covered(key);
                if !needed(key) {
                    dir.alive = false;
                    self.alive_dirs -= 1;
                }
            }
        }
        for i in 0..self.files.len() {
            let node = self.files[i];
            if !node.alive || (node.parent != NO_PARENT && covered_dirs[node.parent as usize]) {
                continue;
            }
            // A folder result is stored under its parent, including a selected root.
            let name = self.pool_str(node.name_off, node.name_len);
            let keep = (node.parent == NO_PARENT || node.flags & FLAG_IS_DIR != 0)
                && covered(&normalize_root_key(Path::new(
                    &self.materialize_path(node.parent, name),
                )));
            if !keep {
                self.files[i].alive = false;
                self.alive_files -= 1;
                self.alive_regular_files -= usize::from(node.flags & FLAG_IS_DIR == 0);
            }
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
        self.pool.capacity()
            + self.dirs.capacity() * std::mem::size_of::<DirNode>()
            + self.files.capacity() * std::mem::size_of::<FileNode>()
            + (self.lookup.heads.capacity() + self.lookup.next.capacity())
                * std::mem::size_of::<u32>()
            + self
                .dir_map
                .keys()
                .map(|k| k.capacity() + std::mem::size_of::<(String, u32)>())
                .sum::<usize>()
    }

    /// Exports a compacted, tombstone-free snapshot of alive directories and files (excluding apps).
    pub(crate) fn export_snapshot(&self) -> Result<IndexStoreSnapshot> {
        // 0 = unknown, 1 = visiting, 2 = reachable alive & acyclic, 3 = dead/unreachable/cyclic.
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
                if !self.dirs[cur].alive {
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

        let mut dir_remap = vec![NO_PARENT; dir_len];
        let mut dirs = Vec::with_capacity(self.alive_dirs);
        let mut pool = String::new();
        let mut ext_map: HashMap<&str, (u32, u16)> = HashMap::with_capacity(self.ext_intern.len());

        for (idx, dir) in self.dirs.iter().enumerate() {
            if state[idx] != 2 {
                continue;
            }
            let new_id = u32::try_from(dirs.len()).map_err(|_| {
                NianlaiError::InvalidInput("snapshot directory count exceeds u32::MAX".into())
            })?;
            if new_id == NO_PARENT {
                return Err(NianlaiError::InvalidInput(
                    "snapshot directory count collides with NO_PARENT".into(),
                ));
            }
            dir_remap[idx] = new_id;
            dirs.push(DirNodeSnap {
                parent: NO_PARENT, // Remapped in the second pass below.
                name_off: 0,
                name_len: 0,
                flags: dir.flags,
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
            let name = slice_str(&self.pool, dir.name_off, dir.name_len);
            let (name_off, name_len) = push_compact_str(&mut pool, name)?;
            let snap_dir = &mut dirs[new_id as usize];
            snap_dir.parent = parent;
            snap_dir.name_off = name_off;
            snap_dir.name_len = name_len;
        }

        let mut files = Vec::with_capacity(self.alive_files);
        for node in &self.files {
            if !node.alive {
                continue;
            }
            let parent = if node.parent == NO_PARENT {
                NO_PARENT
            } else {
                let p_idx = node.parent as usize;
                if p_idx >= dir_len || dir_remap[p_idx] == NO_PARENT {
                    continue;
                }
                dir_remap[p_idx]
            };
            let name = slice_str(&self.pool, node.name_off, node.name_len);
            let (name_off, name_len) = push_compact_str(&mut pool, name)?;
            let (ext_off, ext_len) = if node.ext_len == 0 {
                (0, 0)
            } else {
                let ext = slice_str(&self.pool, node.ext_off, node.ext_len);
                if let Some(&loc) = ext_map.get(ext) {
                    loc
                } else {
                    let loc = push_compact_str(&mut pool, ext)?;
                    ext_map.insert(ext, loc);
                    loc
                }
            };
            files.push(FileNodeSnap {
                id: node.id,
                parent,
                name_off,
                name_len,
                ext_off,
                ext_len,
                category: category_to_u8(node.category),
                size_bytes: node.size_bytes,
                modified_ts: node.modified_ts,
                created_ts: node.created_ts,
                flags: node.flags,
            });
        }

        let mut explicit_root_keys: Vec<String> = self.explicit_root_keys.iter().cloned().collect();
        explicit_root_keys.sort();

        Ok(IndexStoreSnapshot {
            pool,
            dirs,
            files,
            explicit_root_keys,
            next_id: self.next_id,
        })
    }

    /// Validates and replaces arena contents from `snap`, rebuilding lookup maps while preserving
    /// existing launcher `apps`. Returns `(file_count, dir_count)` on success.
    pub(crate) fn load_snapshot(&mut self, snap: IndexStoreSnapshot) -> Result<(usize, usize)> {
        if snap.dirs.len() >= NO_PARENT as usize {
            return Err(NianlaiError::InvalidInput(
                "snapshot directory count exceeds addressable range".into(),
            ));
        }

        for dir in &snap.dirs {
            if dir.parent != NO_PARENT && (dir.parent as usize) >= snap.dirs.len() {
                return Err(NianlaiError::InvalidInput(
                    "snapshot directory parent index out of bounds".into(),
                ));
            }
            validate_span(&snap.pool, dir.name_off, dir.name_len)?;
        }

        // O(N) iterative 3-color cycle detection.
        let mut state = vec![0u8; snap.dirs.len()];
        let mut chain = Vec::new();
        for start in 0..snap.dirs.len() {
            if state[start] == 2 {
                continue;
            }
            chain.clear();
            let mut cur = start;
            loop {
                match state[cur] {
                    2 => break,
                    1 => {
                        return Err(NianlaiError::InvalidInput(
                            "snapshot contains cyclic directory parent chain".into(),
                        ));
                    }
                    _ => {
                        state[cur] = 1;
                        chain.push(cur);
                        let parent = snap.dirs[cur].parent;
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

        let mut dirs = Vec::with_capacity(snap.dirs.len());
        for dir in &snap.dirs {
            dirs.push(DirNode {
                parent: dir.parent,
                name_off: dir.name_off,
                name_len: dir.name_len,
                flags: dir.flags,
                alive: true,
            });
        }

        let mut files = Vec::with_capacity(snap.files.len());
        let mut ext_intern = HashMap::new();
        let mut max_file_id = 0u64;
        for file in &snap.files {
            if file.parent != NO_PARENT && (file.parent as usize) >= dirs.len() {
                return Err(NianlaiError::InvalidInput(
                    "snapshot file parent index out of bounds".into(),
                ));
            }
            validate_span(&snap.pool, file.name_off, file.name_len)?;
            validate_span(&snap.pool, file.ext_off, file.ext_len)?;
            let category = category_from_u8(file.category).ok_or_else(|| {
                NianlaiError::InvalidInput(format!(
                    "snapshot contains invalid file category tag {}",
                    file.category
                ))
            })?;
            if file.ext_len > 0 {
                let ext = slice_str(&snap.pool, file.ext_off, file.ext_len);
                ext_intern
                    .entry(ext.to_owned())
                    .or_insert((file.ext_off, file.ext_len));
            }
            max_file_id = max_file_id.max(file.id);
            files.push(FileNode {
                id: file.id,
                search_letters: crate::search::name_letters(slice_str(
                    &snap.pool,
                    file.name_off,
                    file.name_len,
                )),
                parent: file.parent,
                name_off: file.name_off,
                name_len: file.name_len,
                ext_off: file.ext_off,
                ext_len: file.ext_len,
                category,
                size_bytes: file.size_bytes,
                modified_ts: file.modified_ts,
                created_ts: file.created_ts,
                flags: file.flags,
                alive: true,
            });
        }

        let mut dir_paths: Vec<Option<String>> = vec![None; dirs.len()];
        let mut dir_map = HashMap::with_capacity(dirs.len());
        let mut stack = Vec::new();
        for i in 0..dirs.len() {
            if dir_paths[i].is_some() {
                continue;
            }
            let mut cur = i;
            while dir_paths[cur].is_none() {
                stack.push(cur);
                let p = dirs[cur].parent;
                if p == NO_PARENT {
                    break;
                }
                cur = p as usize;
            }
            while let Some(id) = stack.pop() {
                let d = dirs[id];
                let name = slice_str(&snap.pool, d.name_off, d.name_len);
                let full = if d.parent == NO_PARENT {
                    name.to_owned()
                } else {
                    let parent_path = dir_paths[d.parent as usize].as_deref().unwrap_or("");
                    let mut s = String::with_capacity(parent_path.len() + 1 + name.len());
                    join_into(&mut s, parent_path, name);
                    s
                };
                dir_map.insert(normalize_dir_key(&full), id as u32);
                dir_paths[id] = Some(full);
            }
        }

        let explicit_root_keys: HashSet<String> = snap.explicit_root_keys.into_iter().collect();
        let max_app_id = self
            .apps
            .iter()
            .filter_map(|a| a.file().map(|entry| entry.id))
            .max()
            .unwrap_or(0);
        let next_id = snap
            .next_id
            .max(max_file_id.saturating_add(1))
            .max(max_app_id.saturating_add(1))
            .max(1);
        let alive_dirs = dirs.len();
        let alive_files = files.len();
        let alive_regular_files = files
            .iter()
            .filter(|file| file.flags & FLAG_IS_DIR == 0)
            .count();

        self.pool = snap.pool;
        self.dirs = dirs;
        self.files = files;
        self.lookup.rebuild(&self.files, &self.pool);
        self.dir_map = dir_map;
        self.explicit_root_keys = explicit_root_keys;
        self.ext_intern = ext_intern;
        self.next_id = next_id;
        self.alive_dirs = alive_dirs;
        self.alive_files = alive_files;
        self.alive_regular_files = alive_regular_files;

        Ok((alive_files, alive_dirs))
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

    pub(crate) fn directory_keys(&self) -> impl Iterator<Item = (&str, u32)> {
        self.dir_map.iter().map(|(k, &id)| (k.as_str(), id))
    }

    pub(crate) fn dir_id_by_path(&self, normalized_dir_key: &str) -> Option<u32> {
        self.dir_map.get(normalized_dir_key).copied()
    }

    /// Ensures every directory along `dir_path` exists in the arena and returns its ID.
    pub(crate) fn ensure_dir_chain(&mut self, dir_path: &Path) -> u32 {
        let key = normalize_path_for_match(dir_path);
        if let Some(&id) = self.dir_map.get(&key) {
            let mut cur = id;
            while cur != NO_PARENT {
                let node = &mut self.dirs[cur as usize];
                if !node.alive {
                    node.alive = true;
                    self.alive_dirs += 1;
                }
                cur = node.parent;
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
        ext: &str,
        category: FileCategory,
        size_bytes: u64,
        modified_ts: i64,
        is_hidden: bool,
        is_system: bool,
    ) {
        let name = self.pool_str(self.files[idx].name_off, self.files[idx].name_len);
        let is_dir = (self.files[idx].flags & FLAG_IS_DIR) != 0;
        let flags = build_flags(name, is_hidden, is_system, is_dir);
        let (ext_off, ext_len) = self.intern_ext(ext);
        let node = &mut self.files[idx];
        node.ext_off = ext_off;
        node.ext_len = ext_len;
        node.category = category;
        node.size_bytes = size_bytes;
        node.modified_ts = modified_ts;
        node.flags = flags;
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
                if dir.parent != NO_PARENT && removed[dir.parent as usize] {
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
        for node in &mut self.files {
            if !node.alive {
                continue;
            }
            let in_subtree = node.parent != NO_PARENT && removed[node.parent as usize];
            let is_root_folder_entry = (node.flags & FLAG_IS_DIR) != 0
                && node.parent == root_parent
                && names_equal(
                    slice_str(&self.pool, node.name_off, node.name_len),
                    root_name,
                );
            if in_subtree || is_root_folder_entry {
                node.alive = false;
                self.alive_files -= 1;
                self.alive_regular_files -= usize::from(node.flags & FLAG_IS_DIR == 0);
            }
        }
    }

    /// Reuse a matching tombstone when a USN volume is replayed. A new file
    /// slot per rebuild would cause unbounded growth in the shared arena.
    pub(crate) fn revive_file_index(
        &mut self,
        parent: u32,
        name: &str,
        is_dir: bool,
    ) -> Option<usize> {
        let index = self.matching_indices(parent, name, is_dir).next()?;
        let old = self.files[index];
        if self.pool_str(old.name_off, old.name_len) != name {
            let replacement = self.intern_raw(name);
            let node = &mut self.files[index];
            (node.name_off, node.name_len) = replacement;
            node.search_letters = crate::search::name_letters(name);
        }
        if !self.files[index].alive {
            self.files[index].alive = true;
            self.files[index].created_ts = 0;
            self.alive_files += 1;
            self.alive_regular_files += usize::from(!is_dir);
        }
        Some(index)
    }

    pub(crate) fn find_file_index(&self, parent: u32, name: &str, is_dir: bool) -> Option<usize> {
        self.matching_indices(parent, name, is_dir)
            .find(|&i| self.files[i].alive)
    }

    fn matching_indices<'a>(
        &'a self,
        parent: u32,
        name: &'a str,
        is_dir: bool,
    ) -> impl Iterator<Item = usize> + 'a {
        self.lookup.candidates(parent, name).filter(move |&idx| {
            let node = self.files[idx];
            node.parent == parent
                && ((node.flags & FLAG_IS_DIR) != 0) == is_dir
                && names_equal(slice_str(&self.pool, node.name_off, node.name_len), name)
        })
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

    fn intern_ext(&mut self, ext: &str) -> (u32, u16) {
        let norm = ext.trim().trim_start_matches('.');
        if norm.is_empty() {
            return (0, 0);
        }
        if let Some(&loc) = self.ext_intern.get(norm) {
            return loc;
        }
        let loc = self.intern_raw(norm);
        self.ext_intern.insert(norm.to_owned(), loc);
        loc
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

fn build_flags(name: &str, is_hidden: bool, is_system: bool, is_dir: bool) -> u8 {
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
fn slice_str(pool: &str, off: u32, len: u16) -> &str {
    let start = off as usize;
    let end = start + len as usize;
    &pool[start..end]
}

fn push_compact_str(pool: &mut String, s: &str) -> Result<(u32, u16)> {
    let truncated = truncate_utf8_bytes(s, u16::MAX as usize);
    let off = u32::try_from(pool.len())
        .map_err(|_| NianlaiError::InvalidInput("snapshot string pool exceeds u32::MAX".into()))?;
    if off.checked_add(truncated.len() as u32).is_none() {
        return Err(NianlaiError::InvalidInput(
            "snapshot string pool offset overflow".into(),
        ));
    }
    pool.push_str(truncated);
    Ok((off, truncated.len() as u16))
}

fn validate_span(pool: &str, off: u32, len: u16) -> Result<()> {
    let start = off as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or_else(|| NianlaiError::InvalidInput("snapshot string span overflow".into()))?;
    if end > pool.len() || !pool.is_char_boundary(start) || !pool.is_char_boundary(end) {
        return Err(NianlaiError::InvalidInput(
            "snapshot string span out of bounds or misaligned UTF-8".into(),
        ));
    }
    Ok(())
}

fn join_into(out: &mut String, dir_path: &str, name: &str) {
    out.push_str(dir_path);
    append_segment(out, name);
}

fn append_segment(out: &mut String, seg: &str) {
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
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}
