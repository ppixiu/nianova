//! Compact in-memory NTFS FRN snapshot builder and incremental USN event applier.
//!
//! Contains zero OS calls: operates exclusively on [`UsnSnapshot`] and [`UsnRecordEvent`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use nianlai_ext_sdk::{FileCategory, FileEntry};
use nianlai_platform::{UsnRecordEvent, UsnSnapshot};

use crate::arena::{IndexStore, NO_PARENT};
use crate::exclusion::{ExclusionMatcher, normalize_dir_key};

const NTFS_ROOT_FRN_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
const NTFS_ROOT_RECORD_NUMBER: u64 = 5;
const MAX_PARENT_DEPTH: usize = 256;
// USN_RECORD_V2 has no file length. The service uses a metadata-aware directory
// walk with size limits. Direct snapshot/event users must also fail closed for
// any restrictive size cap, never treating an unknown length as an empty file.
const UNKNOWN_SIZE_UPPER_BOUND: u64 = u64::MAX;

const NODE_FLAG_IS_DIR: u8 = 1 << 0;
const NODE_FLAG_HIDDEN: u8 = 1 << 1;
const NODE_FLAG_SYSTEM: u8 = 1 << 2;

#[derive(Clone, Copy, Debug)]
struct CompactUsnNode {
    frn: u64,
    created_ts: u64,
    parent_frn: u64,
    name_off: u32,
    name_len: u16,
    flags: u8,
    alive: bool,
}

impl CompactUsnNode {
    #[inline]
    fn is_dir(self) -> bool {
        (self.flags & NODE_FLAG_IS_DIR) != 0
    }

    #[inline]
    fn is_hidden(self) -> bool {
        (self.flags & NODE_FLAG_HIDDEN) != 0
    }

    #[inline]
    fn is_system(self) -> bool {
        (self.flags & NODE_FLAG_SYSTEM) != 0
    }
}

struct BfsFrame {
    parent_frn: u64,
    parent_path: String,
    parent_store_dir_id: u32,
    under_root: bool,
    depth: usize,
}

/// Pure FRN-to-path resolver and incremental updater for a single NTFS volume backed by a
/// compact string-pool arena.
pub struct UsnVolumeIndex {
    volume_root: String,
    roots: Vec<PathBuf>,
    root_keys: Vec<String>,
    pool: String,
    nodes: Vec<CompactUsnNode>,
    frn_to_idx: HashMap<u64, u32>,
    needs_refresh: bool,
}

impl UsnVolumeIndex {
    /// Builds a [`UsnVolumeIndex`] from an initial MFT/USN snapshot and populates `store`.
    ///
    /// Traverses top-down via BFS from root FRN `5`, skipping subtrees outside `roots` or
    /// rejected by `matcher` in O(1) without cloning names, retaining excluded children, or
    /// sorting a full resolved list.
    pub fn from_snapshot(
        snapshot: UsnSnapshot,
        roots: &[PathBuf],
        matcher: &ExclusionMatcher,
        store: &mut IndexStore,
    ) -> Self {
        let volume_root = normalize_volume_root(&snapshot.volume_root);
        let root_keys: Vec<String> = roots
            .iter()
            .map(|r| normalize_ci_key(&r.to_string_lossy()))
            .filter(|k| !k.is_empty())
            .collect();

        for root in roots {
            store.add_explicit_root(root);
        }

        let mut index = Self {
            volume_root,
            roots: roots.to_vec(),
            root_keys,
            pool: String::new(),
            nodes: Vec::new(),
            frn_to_idx: HashMap::new(),
            needs_refresh: false,
        };

        if index.root_keys.is_empty() || snapshot.entries.is_empty() {
            return index;
        }

        // Index snapshot entries by parent FRN without cloning any filenames.
        let mut children_by_parent: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut root_entry_flags: Option<(bool, bool)> = None;
        for (idx, entry) in snapshot.entries.iter().enumerate() {
            if is_root_frn(entry.frn) {
                root_entry_flags = Some((entry.is_hidden, entry.is_system));
                continue;
            }
            if is_root_frn(entry.parent_frn) || entry.parent_frn != entry.frn {
                children_by_parent
                    .entry(parent_bucket_key(entry.parent_frn))
                    .or_default()
                    .push(idx);
            }
        }

        let volume_root_key = normalize_ci_key(&index.volume_root);
        let root_is_explicit = index.is_explicit_root_key(&volume_root_key);
        let root_can_contain = index.is_ancestor_of_any_root_key(&volume_root_key);
        if !root_is_explicit && !root_can_contain {
            return index;
        }

        if root_is_explicit
            && matcher.should_exclude_root_dir(Path::new(&index.volume_root), &index.volume_root)
        {
            return index;
        }

        let root_store_dir_id = if root_is_explicit {
            let (root_hidden, root_system) = root_entry_flags.unwrap_or((false, false));
            let dir_id = store.insert_dir(NO_PARENT, &index.volume_root, root_hidden, root_system);
            if root_entry_flags.is_some() {
                insert_store_entry(
                    store,
                    NO_PARENT,
                    &index.volume_root,
                    true,
                    root_hidden,
                    root_system,
                );
            }
            dir_id
        } else {
            NO_PARENT
        };

        let mut visited_frns: HashSet<u64> = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(BfsFrame {
            parent_frn: NTFS_ROOT_RECORD_NUMBER,
            parent_path: index.volume_root.clone(),
            parent_store_dir_id: root_store_dir_id,
            under_root: root_is_explicit,
            depth: 0,
        });

        let mut child_path = String::new();
        while let Some(frame) = queue.pop_front() {
            if frame.depth >= MAX_PARENT_DEPTH {
                continue;
            }
            let Some(child_indices) = children_by_parent.get(&parent_bucket_key(frame.parent_frn))
            else {
                continue;
            };

            for &entry_idx in child_indices {
                let entry = &snapshot.entries[entry_idx];
                if entry.name.len() > u16::MAX as usize {
                    continue;
                }
                if !visited_frns.insert(entry.frn) {
                    continue;
                }

                child_path.clear();
                child_path.push_str(&frame.parent_path);
                append_ntfs_segment(&mut child_path, &entry.name);

                let child_key = normalize_ci_key(&child_path);
                let is_explicit = index.is_explicit_root_key(&child_key);
                let under_root = frame.under_root || is_explicit;

                if !under_root {
                    // Only traverse ancestors that can reach an explicit root; do not run
                    // ExclusionMatcher or insert into IndexStore above configured roots.
                    if entry.is_dir
                        && index.is_ancestor_of_any_root_key(&child_key)
                        && index.upsert_compact_node(
                            entry.frn,
                            entry.parent_frn,
                            &entry.name,
                            true,
                            entry.is_hidden,
                            entry.is_system,
                        )
                    {
                        queue.push_back(BfsFrame {
                            parent_frn: entry.frn,
                            parent_path: child_path.clone(),
                            parent_store_dir_id: NO_PARENT,
                            under_root: false,
                            depth: frame.depth + 1,
                        });
                    }
                    continue;
                }

                if entry.is_dir {
                    let excluded = if is_explicit {
                        matcher.should_exclude_root_dir(Path::new(&child_path), &entry.name)
                    } else {
                        matcher.should_exclude_child_dir(
                            Path::new(&child_path),
                            &entry.name,
                            entry.is_hidden,
                            entry.is_system,
                        )
                    };
                    if excluded {
                        continue;
                    }

                    if !index.upsert_compact_node(
                        entry.frn,
                        entry.parent_frn,
                        &entry.name,
                        true,
                        entry.is_hidden,
                        entry.is_system,
                    ) {
                        continue;
                    }

                    let store_parent_id = if frame.parent_store_dir_id != NO_PARENT {
                        frame.parent_store_dir_id
                    } else {
                        store.ensure_dir_chain(Path::new(&frame.parent_path))
                    };
                    let dir_id = store.insert_dir(
                        store_parent_id,
                        &entry.name,
                        entry.is_hidden,
                        entry.is_system,
                    );
                    insert_store_entry(
                        store,
                        store_parent_id,
                        &entry.name,
                        true,
                        entry.is_hidden,
                        entry.is_system,
                    );

                    if children_by_parent.contains_key(&entry.frn) {
                        queue.push_back(BfsFrame {
                            parent_frn: entry.frn,
                            parent_path: child_path.clone(),
                            parent_store_dir_id: dir_id,
                            under_root: true,
                            depth: frame.depth + 1,
                        });
                    }
                } else {
                    let ext = extract_extension(&entry.name);
                    if matcher.should_exclude_leaf_file(
                        Path::new(&child_path),
                        &entry.name,
                        ext,
                        UNKNOWN_SIZE_UPPER_BOUND,
                        entry.is_hidden,
                        entry.is_system,
                    ) {
                        continue;
                    }

                    if !index.upsert_compact_node(
                        entry.frn,
                        entry.parent_frn,
                        &entry.name,
                        false,
                        entry.is_hidden,
                        entry.is_system,
                    ) {
                        continue;
                    }

                    let store_parent_id = if frame.parent_store_dir_id != NO_PARENT {
                        frame.parent_store_dir_id
                    } else {
                        store.ensure_dir_chain(Path::new(&frame.parent_path))
                    };
                    insert_store_entry(
                        store,
                        store_parent_id,
                        &entry.name,
                        false,
                        entry.is_hidden,
                        entry.is_system,
                    );
                }
            }
        }

        index
    }

    /// Applies incremental USN record events to the compact FRN arena and `store`.
    ///
    /// Returns `true` if `store` was modified. Check [`Self::needs_refresh`] after
    /// each batch for newly visible subtrees missing from the compact snapshot.
    pub fn apply_events(
        &mut self,
        events: &[UsnRecordEvent],
        matcher: &ExclusionMatcher,
        store: &mut IndexStore,
    ) -> bool {
        let mut changed = false;
        let mut children = ChildrenIndex::default();

        for event in events {
            match event {
                UsnRecordEvent::Create(entry) | UsnRecordEvent::CreatedAt(entry, _) => {
                    let created_ts = match event {
                        UsnRecordEvent::CreatedAt(_, ts) => Some(*ts),
                        _ => None,
                    };
                    if entry.name.len() > u16::MAX as usize {
                        continue;
                    }
                    // Skip creates inside untracked/excluded directories in O(1).
                    if !is_root_frn(entry.frn)
                        && !is_root_frn(entry.parent_frn)
                        && !self.contains_frn(entry.parent_frn)
                    {
                        continue;
                    }

                    let old_path = self.resolve_raw_path(entry.frn);
                    let old_parent = self.get_node(entry.frn).map(|n| n.parent_frn);

                    if !self.upsert_compact_node(
                        entry.frn,
                        entry.parent_frn,
                        &entry.name,
                        entry.is_dir,
                        entry.is_hidden,
                        entry.is_system,
                    ) {
                        continue;
                    }
                    if let Some(created) = created_ts
                        && let Some(&idx) = self.frn_to_idx.get(&entry.frn)
                    {
                        self.nodes[idx as usize].created_ts = created;
                    }
                    children.on_insert(old_parent, entry.frn, entry.parent_frn);

                    let new_path = self.resolve_raw_path(entry.frn);
                    if let Some(ref old) = old_path
                        && new_path.as_deref() != Some(old.as_str())
                    {
                        changed |= remove_path_if_present(store, Path::new(old));
                    }

                    if let Some(resolved) = self.resolve_allowed_entry(entry.frn, matcher) {
                        store.upsert_entry_with_created(&resolved, created_ts);
                        changed = true;
                    } else if let Some(ref p) = new_path {
                        changed |= remove_path_if_present(store, Path::new(p));
                        // Do not retain newly created excluded directories/files if previously absent.
                        if old_path.is_none() && !self.is_ancestor_of_any_root_raw(p.as_str()) {
                            self.remove_single_node(entry.frn, &mut children);
                        }
                    }
                }
                UsnRecordEvent::Delete { frn } => {
                    let old_path = self.resolve_raw_path(*frn);
                    let old_is_dir = self.get_node(*frn).is_some_and(CompactUsnNode::is_dir);
                    if old_is_dir {
                        let to_remove = collect_descendant_frns(*frn, children.ensure(&self.nodes));
                        for victim_frn in to_remove {
                            self.remove_single_node(victim_frn, &mut children);
                        }
                    } else {
                        self.remove_single_node(*frn, &mut children);
                    }
                    if let Some(path) = old_path {
                        changed |= remove_path_if_present(store, Path::new(&path));
                    }
                }
                UsnRecordEvent::Rename {
                    frn,
                    parent_frn,
                    name,
                    is_dir,
                    is_hidden,
                    is_system,
                } => {
                    if name.len() > u16::MAX as usize {
                        continue;
                    }
                    let old_path = self.resolve_raw_path(*frn);
                    let old_parent = self.get_node(*frn).map(|n| n.parent_frn);
                    let old_is_dir = self.get_node(*frn).is_some_and(CompactUsnNode::is_dir);
                    let was_visible = *is_dir
                        && old_is_dir
                        && self.resolve_allowed_entry(*frn, matcher).is_some();
                    if let Some(path) = old_path {
                        changed |= remove_path_if_present(store, Path::new(&path));
                    }

                    // Moving into an untracked/excluded parent removes the node subtree from tracking.
                    if !is_root_frn(*frn)
                        && !is_root_frn(*parent_frn)
                        && !self.contains_frn(*parent_frn)
                    {
                        if old_is_dir {
                            let to_remove =
                                collect_descendant_frns(*frn, children.ensure(&self.nodes));
                            for victim_frn in to_remove {
                                self.remove_single_node(victim_frn, &mut children);
                            }
                        } else {
                            self.remove_single_node(*frn, &mut children);
                        }
                        continue;
                    }

                    if !self.upsert_compact_node(
                        *frn,
                        *parent_frn,
                        name,
                        *is_dir,
                        *is_hidden,
                        *is_system,
                    ) {
                        continue;
                    }
                    children.on_insert(old_parent, *frn, *parent_frn);

                    if *is_dir {
                        changed |=
                            self.reindex_subtree(*frn, was_visible, &mut children, matcher, store);
                    } else if let Some(resolved) = self.resolve_allowed_entry(*frn, matcher) {
                        store.upsert_entry_with_created(&resolved, self.created_ts(*frn));
                        changed = true;
                    }
                }
                UsnRecordEvent::BasicInfoChange(entry) => {
                    if entry.name.len() > u16::MAX as usize {
                        continue;
                    }
                    let new_flags =
                        build_node_flags(entry.is_dir, entry.is_hidden, entry.is_system);
                    if let Some(existing) = self.get_node(entry.frn)
                        && existing.parent_frn == entry.parent_frn
                        && existing.flags == new_flags
                        && self.node_name(existing) == entry.name
                    {
                        continue;
                    }
                    if !is_root_frn(entry.frn)
                        && !is_root_frn(entry.parent_frn)
                        && !self.contains_frn(entry.parent_frn)
                    {
                        if let Some(old) = self.resolve_raw_path(entry.frn) {
                            changed |= remove_path_if_present(store, Path::new(&old));
                        }
                        if self.get_node(entry.frn).is_some_and(CompactUsnNode::is_dir) {
                            let to_remove =
                                collect_descendant_frns(entry.frn, children.ensure(&self.nodes));
                            for victim_frn in to_remove {
                                self.remove_single_node(victim_frn, &mut children);
                            }
                        } else {
                            self.remove_single_node(entry.frn, &mut children);
                        }
                        continue;
                    }

                    let old_path = self.resolve_raw_path(entry.frn);
                    let old_meta = self.get_node(entry.frn).map(|n| (n.parent_frn, n.is_dir()));
                    let old_parent = old_meta.map(|(p, _)| p);
                    let was_dir = old_meta.is_some_and(|(_, d)| d);
                    let was_visible = entry.is_dir
                        && was_dir
                        && self.resolve_allowed_entry(entry.frn, matcher).is_some();

                    if !self.upsert_compact_node(
                        entry.frn,
                        entry.parent_frn,
                        &entry.name,
                        entry.is_dir,
                        entry.is_hidden,
                        entry.is_system,
                    ) {
                        continue;
                    }
                    children.on_insert(old_parent, entry.frn, entry.parent_frn);

                    let new_path = self.resolve_raw_path(entry.frn);
                    let path_moved = old_path.as_deref() != new_path.as_deref();
                    if path_moved && let Some(ref old) = old_path {
                        changed |= remove_path_if_present(store, Path::new(old));
                    }

                    if entry.is_dir || was_dir {
                        if let Some(ref p) = new_path {
                            changed |= remove_path_if_present(store, Path::new(p));
                        }
                        if entry.is_dir {
                            changed |= self.reindex_subtree(
                                entry.frn,
                                was_visible,
                                &mut children,
                                matcher,
                                store,
                            );
                        } else if let Some(resolved) =
                            self.resolve_allowed_entry(entry.frn, matcher)
                        {
                            store.upsert_entry(&resolved);
                            changed = true;
                        }
                    } else if let Some(resolved) = self.resolve_allowed_entry(entry.frn, matcher) {
                        store.upsert_entry(&resolved);
                        changed = true;
                    } else if let Some(ref p) = new_path {
                        changed |= remove_path_if_present(store, Path::new(p));
                    }
                }
            }
        }

        changed
    }

    /// True until a fresh snapshot replaces this index. A journal rename carries
    /// only the directory record, never the children filtered out during BFS.
    pub fn needs_refresh(&self) -> bool {
        self.needs_refresh
    }

    /// Returns `true` when `frn` is currently tracked as an alive node in the compact arena.
    pub fn contains_frn(&self, frn: u64) -> bool {
        self.frn_to_idx.contains_key(&frn)
    }

    /// Restricts journal events to the currently published scope on this volume.
    pub fn update_roots(&mut self, roots: &[PathBuf]) {
        if self.roots == roots {
            return;
        }
        self.root_keys = roots
            .iter()
            .map(|root| normalize_dir_key(&root.to_string_lossy()))
            .collect();
        self.roots = roots.to_vec();
    }

    /// Configured root directories tracked on this volume.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Normalized volume root path (e.g. `"D:\\"`).
    pub fn volume_root(&self) -> &str {
        &self.volume_root
    }

    #[inline]
    fn get_node(&self, frn: u64) -> Option<CompactUsnNode> {
        let &idx = self.frn_to_idx.get(&frn)?;
        let node = self.nodes[idx as usize];
        node.alive.then_some(node)
    }

    #[inline]
    fn node_name(&self, node: CompactUsnNode) -> &str {
        let start = node.name_off as usize;
        let end = start + node.name_len as usize;
        &self.pool[start..end]
    }

    fn alloc_name(&mut self, name: &str) -> Option<(u32, u16)> {
        let len = u16::try_from(name.len()).ok()?;
        let off = u32::try_from(self.pool.len()).ok()?;
        off.checked_add(u32::from(len))?;
        self.pool.push_str(name);
        Some((off, len))
    }

    fn upsert_compact_node(
        &mut self,
        frn: u64,
        parent_frn: u64,
        name: &str,
        is_dir: bool,
        is_hidden: bool,
        is_system: bool,
    ) -> bool {
        let flags = build_node_flags(is_dir, is_hidden, is_system);
        if let Some(&idx) = self.frn_to_idx.get(&frn) {
            let existing = self.nodes[idx as usize];
            let (name_off, name_len) = if self.node_name(existing) == name {
                (existing.name_off, existing.name_len)
            } else {
                let Some(loc) = self.alloc_name(name) else {
                    return false;
                };
                loc
            };
            let node = &mut self.nodes[idx as usize];
            node.parent_frn = parent_frn;
            node.name_off = name_off;
            node.name_len = name_len;
            node.flags = flags;
            node.alive = true;
            return true;
        }

        let Ok(idx) = u32::try_from(self.nodes.len()) else {
            return false;
        };
        let Some((name_off, name_len)) = self.alloc_name(name) else {
            return false;
        };
        self.nodes.push(CompactUsnNode {
            frn,
            created_ts: 0,
            parent_frn,
            name_off,
            name_len,
            flags,
            alive: true,
        });
        self.frn_to_idx.insert(frn, idx);
        true
    }

    fn created_ts(&self, frn: u64) -> Option<u64> {
        self.get_node(frn)
            .map(|node| node.created_ts)
            .filter(|ts| *ts != 0)
    }

    fn remove_single_node(&mut self, frn: u64, children: &mut ChildrenIndex) {
        if let Some(idx) = self.frn_to_idx.remove(&frn) {
            let node = &mut self.nodes[idx as usize];
            let old_parent = node.parent_frn;
            node.alive = false;
            children.on_remove(old_parent, frn);
        }
    }

    fn resolve_raw_path(&self, frn: u64) -> Option<String> {
        if is_root_frn(frn) {
            return Some(self.volume_root.clone());
        }
        let chain = self.walk_ancestors(frn)?;
        let mut full = self.volume_root.clone();
        for idx in chain {
            append_ntfs_segment(&mut full, self.node_name(self.nodes[idx as usize]));
        }
        Some(full)
    }

    fn resolve_allowed_entry(&self, frn: u64, matcher: &ExclusionMatcher) -> Option<FileEntry> {
        if self.root_keys.is_empty() {
            return None;
        }

        if is_root_frn(frn) {
            let root_key = normalize_ci_key(&self.volume_root);
            if !self.is_under_any_root_key(&root_key) {
                return None;
            }
            if matcher.should_exclude_root_dir(Path::new(&self.volume_root), &self.volume_root) {
                return None;
            }
            let node = self.get_node(frn);
            return Some(FileEntry {
                id: 0,
                name: self.volume_root.clone(),
                path: self.volume_root.clone(),
                parent_dir: String::new(),
                extension: String::new(),
                category: FileCategory::Folder,
                size_bytes: 0,
                modified_ts: 0,
                is_dir: true,
                is_hidden: node.is_some_and(CompactUsnNode::is_hidden),
                is_system: node.is_some_and(CompactUsnNode::is_system),
            });
        }

        let chain = self.walk_ancestors(frn)?;
        let depth = chain.len();
        let mut current_path = self.volume_root.clone();
        let mut parent_dir = self.volume_root.clone();

        for (pos, idx) in chain.into_iter().enumerate() {
            let node = self.nodes[idx as usize];
            let name = self.node_name(node);
            let is_leaf = pos + 1 == depth;
            if is_leaf {
                parent_dir = current_path.clone();
            }
            append_ntfs_segment(&mut current_path, name);

            let norm_key = normalize_ci_key(&current_path);
            let is_explicit_root = self.is_explicit_root_key(&norm_key);
            let under_root = self.is_under_any_root_key(&norm_key);

            if !is_leaf {
                if under_root {
                    let excluded = if is_explicit_root {
                        matcher.should_exclude_root_dir(Path::new(&current_path), name)
                    } else {
                        matcher.should_exclude_child_dir(
                            Path::new(&current_path),
                            name,
                            node.is_hidden(),
                            node.is_system(),
                        )
                    };
                    if excluded {
                        return None;
                    }
                }
                continue;
            }

            if !under_root {
                return None;
            }

            let excluded = if node.is_dir() {
                if is_explicit_root {
                    matcher.should_exclude_root_dir(Path::new(&current_path), name)
                } else {
                    matcher.should_exclude_child_dir(
                        Path::new(&current_path),
                        name,
                        node.is_hidden(),
                        node.is_system(),
                    )
                }
            } else {
                let ext = extract_extension(name);
                matcher.should_exclude_leaf_file(
                    Path::new(&current_path),
                    name,
                    ext,
                    UNKNOWN_SIZE_UPPER_BOUND,
                    node.is_hidden(),
                    node.is_system(),
                )
            };
            if excluded {
                return None;
            }

            let extension = if node.is_dir() {
                String::new()
            } else {
                extract_extension(name).to_owned()
            };
            return Some(FileEntry {
                id: 0,
                name: name.to_owned(),
                path: current_path,
                parent_dir,
                category: FileCategory::from_extension(&extension, node.is_dir()),
                extension,
                size_bytes: 0,
                modified_ts: 0,
                is_dir: node.is_dir(),
                is_hidden: node.is_hidden(),
                is_system: node.is_system(),
            });
        }

        None
    }

    fn walk_ancestors(&self, frn: u64) -> Option<Vec<u32>> {
        let mut chain = Vec::new();
        let mut seen = Vec::new();
        let mut cur = frn;

        loop {
            if is_root_frn(cur) {
                break;
            }
            if chain.len() >= MAX_PARENT_DEPTH || seen.contains(&cur) {
                return None;
            }
            let &idx = self.frn_to_idx.get(&cur)?;
            let node = self.nodes[idx as usize];
            if !node.alive {
                return None;
            }
            seen.push(cur);
            chain.push(idx);
            cur = node.parent_frn;
        }

        if chain.is_empty() {
            return None;
        }
        chain.reverse();
        Some(chain)
    }

    #[inline]
    fn is_explicit_root_key(&self, candidate_key: &str) -> bool {
        self.root_keys.iter().any(|k| k == candidate_key)
    }

    fn is_under_any_root_key(&self, candidate_key: &str) -> bool {
        self.root_keys.iter().any(|root_key| {
            if candidate_key == root_key {
                return true;
            }
            candidate_key
                .strip_prefix(root_key.as_str())
                .is_some_and(|rest| root_key.ends_with('/') || rest.starts_with('/'))
        })
    }

    fn is_ancestor_of_any_root_key(&self, candidate_key: &str) -> bool {
        self.root_keys.iter().any(|root_key| {
            root_key
                .strip_prefix(candidate_key)
                .is_some_and(|rest| candidate_key.ends_with('/') || rest.starts_with('/'))
        })
    }

    fn is_ancestor_of_any_root_raw(&self, raw_path: &str) -> bool {
        let key = normalize_ci_key(raw_path);
        self.is_ancestor_of_any_root_key(&key)
    }

    fn reindex_subtree(
        &mut self,
        root_frn: u64,
        was_visible: bool,
        children: &mut ChildrenIndex,
        matcher: &ExclusionMatcher,
        store: &mut IndexStore,
    ) -> bool {
        let Some(root_entry) = self.resolve_allowed_entry(root_frn, matcher) else {
            return false;
        };

        store.upsert_entry_with_created(&root_entry, self.created_ts(root_frn));
        if !was_visible {
            self.needs_refresh = true;
            return true;
        }
        let children_by_parent = children.ensure(&self.nodes);
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        visited.insert(root_frn);
        queue.push_back(root_frn);

        // BFS visits parents strictly before children, so no sort is required.
        while let Some(parent_frn) = queue.pop_front() {
            if let Some(children) = children_by_parent.get(&parent_frn) {
                for &child_frn in children {
                    if !visited.insert(child_frn) {
                        continue;
                    }
                    if let Some(resolved) = self.resolve_allowed_entry(child_frn, matcher) {
                        let is_dir = resolved.is_dir;
                        store.upsert_entry_with_created(&resolved, self.created_ts(child_frn));
                        if is_dir {
                            queue.push_back(child_frn);
                        }
                    }
                }
            }
        }
        true
    }
}

#[derive(Default)]
struct ChildrenIndex(Option<HashMap<u64, Vec<u64>>>);

impl ChildrenIndex {
    fn ensure<'a>(&'a mut self, nodes: &[CompactUsnNode]) -> &'a HashMap<u64, Vec<u64>> {
        self.0.get_or_insert_with(|| {
            let mut map: HashMap<u64, Vec<u64>> = HashMap::new();
            for node in nodes {
                if node.alive && !is_root_frn(node.frn) {
                    map.entry(node.parent_frn).or_default().push(node.frn);
                }
            }
            map
        })
    }

    fn on_insert(&mut self, old_parent: Option<u64>, frn: u64, new_parent: u64) {
        let Some(map) = self.0.as_mut() else {
            return;
        };
        if is_root_frn(frn) || old_parent == Some(new_parent) {
            return;
        }
        if let Some(prev) = old_parent
            && let Some(siblings) = map.get_mut(&prev)
        {
            siblings.retain(|&id| id != frn);
        }
        let siblings = map.entry(new_parent).or_default();
        if !siblings.contains(&frn) {
            siblings.push(frn);
        }
    }

    fn on_remove(&mut self, old_parent: u64, frn: u64) {
        let Some(map) = self.0.as_mut() else {
            return;
        };
        if let Some(siblings) = map.get_mut(&old_parent) {
            siblings.retain(|&id| id != frn);
        }
        map.remove(&frn);
    }
}

fn collect_descendant_frns(root_frn: u64, children_by_parent: &HashMap<u64, Vec<u64>>) -> Vec<u64> {
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    let mut queue = VecDeque::new();
    visited.insert(root_frn);
    order.push(root_frn);
    queue.push_back(root_frn);

    while let Some(parent_frn) = queue.pop_front() {
        if let Some(children) = children_by_parent.get(&parent_frn) {
            for &child_frn in children {
                if visited.insert(child_frn) {
                    order.push(child_frn);
                    queue.push_back(child_frn);
                }
            }
        }
    }
    order
}

#[inline]
fn build_node_flags(is_dir: bool, is_hidden: bool, is_system: bool) -> u8 {
    let mut flags = 0u8;
    if is_dir {
        flags |= NODE_FLAG_IS_DIR;
    }
    if is_hidden {
        flags |= NODE_FLAG_HIDDEN;
    }
    if is_system {
        flags |= NODE_FLAG_SYSTEM;
    }
    flags
}

#[inline]
fn is_root_frn(frn: u64) -> bool {
    (frn & NTFS_ROOT_FRN_MASK) == NTFS_ROOT_RECORD_NUMBER
}

#[inline]
fn parent_bucket_key(parent_frn: u64) -> u64 {
    if is_root_frn(parent_frn) {
        NTFS_ROOT_RECORD_NUMBER
    } else {
        parent_frn
    }
}

fn normalize_volume_root(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut s = trimmed.replace('/', "\\");
    if !s.ends_with('\\') {
        s.push('\\');
    }
    s
}

fn normalize_ci_key(raw: &str) -> String {
    normalize_dir_key(raw).to_lowercase()
}

fn append_ntfs_segment(base: &mut String, seg: &str) {
    if !base.ends_with('\\') && !base.ends_with('/') {
        base.push('\\');
    }
    base.push_str(seg);
}

fn extract_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => &name[idx + 1..],
        _ => "",
    }
}

fn insert_store_entry(
    store: &mut IndexStore,
    parent_id: u32,
    name: &str,
    is_dir: bool,
    is_hidden: bool,
    is_system: bool,
) {
    let ext = if is_dir { "" } else { extract_extension(name) };
    let category = FileCategory::from_extension(ext, is_dir);
    if let Some(idx) = store.revive_file_index(parent_id, name, is_dir) {
        store.update_file_node(idx, ext, category, 0, 0, is_hidden, is_system);
    } else {
        store.insert_file(parent_id, name, ext, category, 0, 0, is_hidden, is_system);
    }
}

fn remove_path_if_present(store: &mut IndexStore, path: &Path) -> bool {
    let before = (store.len(), store.dir_count());
    store.remove_path(path);
    (store.len(), store.dir_count()) != before
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExclusionConfig;
    use nianlai_platform::{UsnJournalCursor, UsnVolumeEntry};

    fn snapshot(drive: &str) -> UsnSnapshot {
        UsnSnapshot {
            volume_root: drive.into(),
            cursor: UsnJournalCursor {
                journal_id: 1,
                next_usn: 1,
            },
            entries: vec![
                UsnVolumeEntry {
                    frn: 10,
                    parent_frn: 5,
                    name: "data".into(),
                    is_dir: true,
                    is_hidden: true,
                    is_system: false,
                },
                UsnVolumeEntry {
                    frn: 11,
                    parent_frn: 10,
                    name: "item.txt".into(),
                    is_dir: false,
                    is_hidden: false,
                    is_system: false,
                },
            ],
        }
    }

    #[test]
    fn only_newly_visible_directories_need_a_fresh_snapshot() {
        let matcher = ExclusionMatcher::compile(&ExclusionConfig {
            exclude_hidden: true,
            ..Default::default()
        })
        .unwrap();
        let roots = [PathBuf::from(r"D:\data")];
        let mut store = IndexStore::new();
        let mut snap = snapshot(r"D:\");
        let mut dir = UsnVolumeEntry {
            frn: 20,
            parent_frn: 10,
            name: "invisible".into(),
            is_dir: true,
            is_hidden: true,
            is_system: false,
        };
        snap.entries.push(dir.clone());
        let mut index = UsnVolumeIndex::from_snapshot(snap, &roots, &matcher, &mut store);
        assert!(!index.contains_frn(dir.frn));
        let new_folder = UsnVolumeEntry {
            frn: 21,
            name: "new".into(),
            is_hidden: false,
            ..dir.clone()
        };
        let rename = |frn, parent_frn, name: &str| UsnRecordEvent::Rename {
            frn,
            parent_frn,
            name: name.to_owned(),
            is_dir: true,
            is_hidden: false,
            is_system: false,
        };
        index.apply_events(
            &[
                UsnRecordEvent::Create(new_folder),
                rename(21, 10, "existing"),
                rename(22, 10, "node_modules"),
                rename(23, 5, "outside"),
            ],
            &matcher,
            &mut store,
        );
        assert!(!index.needs_refresh());
        dir.is_hidden = false;
        assert!(index.apply_events(
            &[UsnRecordEvent::BasicInfoChange(dir)],
            &matcher,
            &mut store
        ));
        assert!(index.needs_refresh());
    }

    #[test]
    fn unknown_size_is_not_an_empty_file_in_snapshots_or_events() {
        let mut store = IndexStore::new();
        let matcher = ExclusionMatcher::compile(&ExclusionConfig {
            max_file_size_bytes: Some(1),
            ..Default::default()
        })
        .unwrap();
        let snapshot = snapshot(r"D:\");
        let mut entry = snapshot.entries[1].clone();
        let mut index = UsnVolumeIndex::from_snapshot(
            snapshot,
            &[PathBuf::from(r"D:\data")],
            &matcher,
            &mut store,
        );
        assert!(index.contains_frn(10));
        assert!(!index.contains_frn(11));
        entry.frn = 12;
        assert!(!index.apply_events(&[UsnRecordEvent::Create(entry)], &matcher, &mut store));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn appending_a_volume_preserves_explicit_roots_on_previous_volumes() {
        let mut store = IndexStore::new();
        let matcher = ExclusionMatcher::compile(&ExclusionConfig {
            exclude_hidden: true,
            ..Default::default()
        })
        .unwrap();
        for drive in [r"D:\", r"E:\"] {
            let root = PathBuf::from(format!("{drive}data"));
            UsnVolumeIndex::from_snapshot(snapshot(drive), &[root], &matcher, &mut store);
        }
        assert_eq!(store.len(), 4);
        assert_eq!(store.prune(&matcher), 0);
    }
}
