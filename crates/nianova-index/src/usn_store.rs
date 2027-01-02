//! Compact in-memory NTFS FRN snapshot builder and incremental USN event applier.
//!
//! Contains zero OS calls: operates exclusively on [`UsnSnapshot`] and [`UsnRecordEvent`].
//! Only directory FRN nodes are kept in `nodes`/`pool`; leaf files live solely in
//! `IndexStore` and are addressed via `file_frn_to_store` (`frn -> store file index`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use nianova_ext_sdk::{FileCategory, FileEntry};
use nianova_platform::{UsnRecordEvent, UsnSnapshot};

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

const FRN_EMPTY: u64 = u64::MAX;
const FRN_TOMBSTONE: u64 = u64::MAX - 1;

/// Compact open-addressing map from `file_frn` to `IndexStore` file slot index.
/// Parallel `u64`/`u32` arrays avoid tuple padding (~16 B per entry at max 0.75 load).
#[derive(Default)]
struct FlatFrnMap {
    keys: Vec<u64>,
    vals: Vec<u32>,
    len: usize,
    used: usize,
}

impl FlatFrnMap {
    #[inline]
    fn hash_key(key: u64) -> usize {
        let mut x = key.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (x ^ (x >> 31)) as usize
    }

    #[inline]
    fn insert_no_grow(&mut self, key: u64, val: u32) {
        let cap = self.keys.len();
        let mut slot = Self::hash_key(key) & (cap - 1);
        let mut first_tombstone: Option<usize> = None;
        loop {
            let k = self.keys[slot];
            if k == FRN_EMPTY {
                if let Some(ts) = first_tombstone {
                    self.keys[ts] = key;
                    self.vals[ts] = val;
                    // 墓碑槽本就计入 used，复用墓碑只增加存活计数 len。
                    self.len += 1;
                    return;
                }
                self.keys[slot] = key;
                self.vals[slot] = val;
                self.len += 1;
                self.used += 1;
                return;
            }
            if k == key {
                self.vals[slot] = val;
                return;
            }
            if k == FRN_TOMBSTONE {
                first_tombstone.get_or_insert(slot);
            }
            slot = (slot + 1) & (cap - 1);
        }
    }

    fn rehash(&mut self, cap: usize) {
        let cap = cap.max(16).next_power_of_two();
        let old_keys = std::mem::replace(&mut self.keys, vec![FRN_EMPTY; cap]);
        let old_vals = std::mem::replace(&mut self.vals, vec![u32::MAX; cap]);
        self.len = 0;
        self.used = 0;
        for (k, v) in old_keys.into_iter().zip(old_vals) {
            if k != FRN_EMPTY && k != FRN_TOMBSTONE {
                self.insert_no_grow(k, v);
            }
        }
    }

    fn target_cap(&self) -> usize {
        let min_buckets = (self.len().max(1) * 4) / 3 + 1;
        min_buckets.next_power_of_two().max(16)
    }

    fn get(&self, key: u64) -> Option<u32> {
        if self.keys.is_empty() || key >= FRN_TOMBSTONE {
            return None;
        }
        let cap = self.keys.len();
        let mut slot = Self::hash_key(key) & (cap - 1);
        loop {
            let k = self.keys[slot];
            if k == FRN_EMPTY {
                return None;
            }
            if k == key {
                return Some(self.vals[slot]);
            }
            slot = (slot + 1) & (cap - 1);
        }
    }

    fn insert(&mut self, key: u64, val: u32) {
        if key >= FRN_TOMBSTONE {
            return;
        }
        if self.keys.is_empty() {
            self.rehash(64);
        } else if (self.used + 1) * 4 >= self.keys.len() * 3 {
            self.rehash(self.keys.len() * 2);
        } else if self.used > self.len * 2 && self.keys.len() >= 64 {
            self.rehash(self.keys.len());
        }
        self.insert_no_grow(key, val);
    }

    fn remove(&mut self, key: u64) -> Option<u32> {
        if self.keys.is_empty() {
            return None;
        }
        let cap = self.keys.len();
        let mut slot = Self::hash_key(key) & (cap - 1);
        loop {
            let k = self.keys[slot];
            if k == FRN_EMPTY {
                return None;
            }
            if k == key {
                let old = self.vals[slot];
                self.keys[slot] = FRN_TOMBSTONE;
                self.vals[slot] = u32::MAX;
                self.len = self.len.saturating_sub(1);
                return Some(old);
            }
            slot = (slot + 1) & (cap - 1);
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    fn entries(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.keys
            .iter()
            .zip(self.vals.iter())
            .filter(|(k, _)| **k != FRN_EMPTY && **k != FRN_TOMBSTONE)
            .map(|(k, v)| (*k, *v))
    }

    fn retain(&mut self, mut keep: impl FnMut(u32) -> bool) {
        for slot in 0..self.keys.len() {
            let k = self.keys[slot];
            if k == FRN_EMPTY || k == FRN_TOMBSTONE {
                continue;
            }
            if !keep(self.vals[slot]) {
                self.keys[slot] = FRN_TOMBSTONE;
                self.vals[slot] = u32::MAX;
                self.len = self.len.saturating_sub(1);
            }
        }
        if !self.keys.is_empty() && self.used > self.len * 2 {
            self.rehash(self.target_cap());
        }
    }

    fn remap_values(&mut self, remap: &[u32]) {
        for slot in 0..self.keys.len() {
            let k = self.keys[slot];
            if k == FRN_EMPTY || k == FRN_TOMBSTONE {
                continue;
            }
            let old = self.vals[slot] as usize;
            let new = remap.get(old).copied().unwrap_or(u32::MAX);
            if new != u32::MAX {
                self.vals[slot] = new;
            } else {
                self.keys[slot] = FRN_TOMBSTONE;
                self.vals[slot] = u32::MAX;
                self.len = self.len.saturating_sub(1);
            }
        }
        if !self.keys.is_empty() && self.used > self.len * 2 {
            self.rehash(self.target_cap());
        }
    }

    fn shrink_to_fit(&mut self) {
        let target = self.target_cap();
        if target != self.keys.len() || self.used != self.len {
            self.rehash(target);
        }
        self.keys.shrink_to_fit();
        self.vals.shrink_to_fit();
    }

    fn estimated_bytes(&self) -> usize {
        self.keys.capacity() * std::mem::size_of::<u64>()
            + self.vals.capacity() * std::mem::size_of::<u32>()
    }
}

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

struct LeafSubentry {
    frn: u64,
    rel_path: String,
    created_ts: Option<u64>,
    is_hidden: bool,
    is_system: bool,
}

/// Pure FRN-to-path resolver and incremental updater for a single NTFS volume backed by a
/// compact string-pool arena. Only directory nodes are stored in the FRN tree; leaf files
/// are indexed once in `IndexStore` and referenced via `file_frn_to_store`.
pub struct UsnVolumeIndex {
    volume_root: String,
    roots: Vec<PathBuf>,
    root_keys: Vec<String>,
    pool: String,
    nodes: Vec<CompactUsnNode>,
    dir_frn_to_idx: HashMap<u64, u32>,
    file_frn_to_store: FlatFrnMap,
    needs_refresh: bool,
}

impl UsnVolumeIndex {
    /// Builds a [`UsnVolumeIndex`] from an initial MFT/USN snapshot and populates `store`.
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
            dir_frn_to_idx: HashMap::new(),
            file_frn_to_store: FlatFrnMap::default(),
            needs_refresh: false,
        };

        if index.root_keys.is_empty() || snapshot.is_empty() {
            return index;
        }

        let records = snapshot.records();
        let mut root_entry_flags: Option<(bool, bool)> = None;
        let mut parent_to_bucket: HashMap<u64, u32> = HashMap::new();
        let mut entry_bucket: Vec<u32> = Vec::with_capacity(records.len());
        let mut bucket_counts: Vec<u32> = Vec::new();

        for rec in records {
            if is_root_frn(rec.frn) {
                root_entry_flags = Some((rec.is_hidden(), rec.is_system()));
                entry_bucket.push(u32::MAX);
                continue;
            }
            if !is_root_frn(rec.parent_frn) && rec.parent_frn == rec.frn {
                entry_bucket.push(u32::MAX);
                continue;
            }
            let key = parent_bucket_key(rec.parent_frn);
            let bucket = match parent_to_bucket.get(&key) {
                Some(&b) => b,
                None => {
                    let b = bucket_counts.len() as u32;
                    parent_to_bucket.insert(key, b);
                    bucket_counts.push(0);
                    b
                }
            };
            bucket_counts[bucket as usize] += 1;
            entry_bucket.push(bucket);
        }

        // Build CSR: offsets of length bucket_count + 1 and a flat array of record indices.
        let mut csr_offsets = Vec::with_capacity(bucket_counts.len() + 1);
        csr_offsets.push(0u32);
        for &count in &bucket_counts {
            let next = csr_offsets
                .last()
                .copied()
                .unwrap_or(0)
                .saturating_add(count);
            csr_offsets.push(next);
        }
        let mut children_indices = vec![0u32; csr_offsets.last().copied().unwrap_or(0) as usize];
        let mut write_cursor: Vec<u32> = csr_offsets[..bucket_counts.len()].to_vec();
        for (idx, &bucket) in entry_bucket.iter().enumerate() {
            if bucket == u32::MAX {
                continue;
            }
            let cursor = &mut write_cursor[bucket as usize];
            children_indices[*cursor as usize] = idx as u32;
            *cursor += 1;
        }
        drop(entry_bucket);
        drop(bucket_counts);
        drop(write_cursor);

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

        // Bitset tracks visited record indices; directory FRN HashSet guards cycles.
        let mut visited_entries = vec![0u64; records.len().div_ceil(64)];
        let mut visited_dir_frns: HashSet<u64> = HashSet::new();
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
            let Some(bucket_entries) = csr_children(
                frame.parent_frn,
                &parent_to_bucket,
                &csr_offsets,
                &children_indices,
            ) else {
                continue;
            };

            for &entry_idx_u32 in bucket_entries {
                let entry_idx = entry_idx_u32 as usize;
                if bitset_test_and_set(&mut visited_entries, entry_idx) {
                    continue;
                }
                let rec = records[entry_idx];
                if rec.is_dir() {
                    if !visited_dir_frns.insert(rec.frn) || index.contains_frn(rec.frn) {
                        continue;
                    }
                } else if index.contains_frn(rec.frn) {
                    // Duplicate FRN: first record wins, skip later duplicates.
                    continue;
                }
                let name = snapshot.record_name(&rec);

                child_path.clear();
                child_path.push_str(&frame.parent_path);
                append_ntfs_segment(&mut child_path, name);

                let child_key = normalize_ci_key(&child_path);
                let is_explicit = index.is_explicit_root_key(&child_key);
                let under_root = frame.under_root || is_explicit;

                if !under_root {
                    // Only traverse ancestors that can reach an explicit root; do not run
                    // ExclusionMatcher or insert into IndexStore above configured roots.
                    if rec.is_dir()
                        && index.is_ancestor_of_any_root_key(&child_key)
                        && index.upsert_dir_node(
                            rec.frn,
                            rec.parent_frn,
                            name,
                            rec.is_hidden(),
                            rec.is_system(),
                        )
                    {
                        queue.push_back(BfsFrame {
                            parent_frn: rec.frn,
                            parent_path: child_path.clone(),
                            parent_store_dir_id: NO_PARENT,
                            under_root: false,
                            depth: frame.depth + 1,
                        });
                    }
                    continue;
                }

                if rec.is_dir() {
                    let excluded = if is_explicit {
                        matcher.should_exclude_root_dir(Path::new(&child_path), name)
                    } else {
                        matcher.should_exclude_child_dir(
                            Path::new(&child_path),
                            name,
                            rec.is_hidden(),
                            rec.is_system(),
                        )
                    };
                    if excluded {
                        continue;
                    }

                    if !index.upsert_dir_node(
                        rec.frn,
                        rec.parent_frn,
                        name,
                        rec.is_hidden(),
                        rec.is_system(),
                    ) {
                        continue;
                    }

                    let store_parent_id = if frame.parent_store_dir_id != NO_PARENT {
                        frame.parent_store_dir_id
                    } else {
                        store.ensure_dir_chain(Path::new(&frame.parent_path))
                    };
                    let dir_id =
                        store.insert_dir(store_parent_id, name, rec.is_hidden(), rec.is_system());
                    insert_store_entry(
                        store,
                        store_parent_id,
                        name,
                        true,
                        rec.is_hidden(),
                        rec.is_system(),
                    );

                    if csr_children(rec.frn, &parent_to_bucket, &csr_offsets, &children_indices)
                        .is_some()
                    {
                        queue.push_back(BfsFrame {
                            parent_frn: rec.frn,
                            parent_path: child_path.clone(),
                            parent_store_dir_id: dir_id,
                            under_root: true,
                            depth: frame.depth + 1,
                        });
                    }
                } else {
                    let ext = extract_extension(name);
                    if matcher.should_exclude_leaf_file(
                        Path::new(&child_path),
                        name,
                        ext,
                        UNKNOWN_SIZE_UPPER_BOUND,
                        rec.is_hidden(),
                        rec.is_system(),
                    ) {
                        continue;
                    }

                    let store_parent_id = if frame.parent_store_dir_id != NO_PARENT {
                        frame.parent_store_dir_id
                    } else {
                        store.ensure_dir_chain(Path::new(&frame.parent_path))
                    };
                    let file_idx = insert_store_entry(
                        store,
                        store_parent_id,
                        name,
                        false,
                        rec.is_hidden(),
                        rec.is_system(),
                    );
                    if let Ok(slot) = u32::try_from(file_idx) {
                        index.file_frn_to_store.insert(rec.frn, slot);
                    }
                }
            }
        }

        drop(csr_offsets);
        drop(children_indices);
        drop(parent_to_bucket);
        drop(visited_entries);
        drop(visited_dir_frns);

        index.shrink_to_fit();
        index
    }

    /// Shrinks internal string pool, directory node vector, and FRN maps to fit live contents.
    pub fn shrink_to_fit(&mut self) {
        self.pool.shrink_to_fit();
        self.nodes.shrink_to_fit();
        self.dir_frn_to_idx.shrink_to_fit();
        self.file_frn_to_store.shrink_to_fit();
    }

    /// Estimates heap memory used by this volume's compact index structures.
    pub fn estimated_bytes(&self) -> usize {
        let root_key_bytes: usize = self.root_keys.iter().map(|k| k.capacity()).sum();
        let root_path_bytes: usize = self.roots.iter().map(|p| p.as_os_str().len()).sum();
        self.pool.capacity()
            + self.nodes.capacity() * std::mem::size_of::<CompactUsnNode>()
            + self.dir_frn_to_idx.capacity() * std::mem::size_of::<(u64, u32)>()
            + self.file_frn_to_store.estimated_bytes()
            + self.volume_root.capacity()
            + root_key_bytes
            + self.root_keys.len() * std::mem::size_of::<String>()
            + root_path_bytes
            + self.roots.len() * std::mem::size_of::<PathBuf>()
    }

    /// Remaps all leaf `store_idx` values after `IndexStore` compaction; entries mapping to
    /// `u32::MAX` (pruned) are dropped.
    pub fn remap_store_indices(&mut self, remap: &[u32]) {
        self.file_frn_to_store.remap_values(remap);
    }

    /// Drops leaf `file_frn_to_store` entries whose referenced `store` slot is no longer a live leaf.
    pub fn prune_dead_store_refs(&mut self, store: &IndexStore) {
        self.file_frn_to_store.retain(|idx| {
            store
                .files()
                .get(idx as usize)
                .is_some_and(|f| f.is_alive() && !f.is_dir())
        });
    }

    /// Applies incremental USN record events to the compact FRN arena and `store`.
    pub fn apply_events(
        &mut self,
        events: &[UsnRecordEvent],
        matcher: &ExclusionMatcher,
        store: &mut IndexStore,
    ) -> bool {
        let mut changed = false;
        let mut needs_dead_ref_prune = false;
        let mut children = ChildrenIndex::default();
        let mut path_buf = String::new();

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

                    if !entry.is_dir {
                        // FRN transitioned from directory to file: clean directory tree & subtree.
                        if self.get_node(entry.frn).is_some() {
                            let old_dir_path = self.resolve_raw_path(entry.frn);
                            needs_dead_ref_prune |=
                                self.remove_dir_tracking(entry.frn, &mut children);
                            if let Some(ref p) = old_dir_path {
                                changed |= remove_path_if_present(store, Path::new(p));
                            }
                        }
                        let old_idx = self.file_frn_to_store.get(entry.frn);
                        if let Some(pid) = self.leaf_store_parent(
                            store,
                            entry.parent_frn,
                            &entry.name,
                            entry.is_hidden,
                            entry.is_system,
                            matcher,
                            &mut path_buf,
                        ) {
                            let effective_created = created_ts
                                .or_else(|| old_idx.and_then(|i| store.created_ts(i as usize)));
                            let new_idx = insert_leaf_file(
                                store,
                                pid,
                                &entry.name,
                                entry.is_hidden,
                                entry.is_system,
                                effective_created,
                            );
                            if let Some(oi) = old_idx
                                && oi as usize != new_idx
                            {
                                store.remove_file_by_index(oi as usize);
                            }
                            if let Ok(slot) = u32::try_from(new_idx) {
                                self.file_frn_to_store.insert(entry.frn, slot);
                            }
                            changed = true;
                        } else if let Some(oi) = self.file_frn_to_store.remove(entry.frn) {
                            changed |= store.remove_file_by_index(oi as usize);
                        }
                        continue;
                    }

                    // Directory Create.
                    if let Some(old_leaf) = self.file_frn_to_store.remove(entry.frn) {
                        changed |= store.remove_file_by_index(old_leaf as usize);
                    }
                    let old_path = self.resolve_raw_path(entry.frn);
                    let old_parent = self.get_node(entry.frn).map(|n| n.parent_frn);

                    if !self.upsert_dir_node(
                        entry.frn,
                        entry.parent_frn,
                        &entry.name,
                        entry.is_hidden,
                        entry.is_system,
                    ) {
                        continue;
                    }
                    if let Some(created) = created_ts
                        && let Some(&idx) = self.dir_frn_to_idx.get(&entry.frn)
                    {
                        self.nodes[idx as usize].created_ts = created;
                    }
                    children.on_insert(old_parent, entry.frn, entry.parent_frn);

                    let new_path = self.resolve_raw_path(entry.frn);
                    if let Some(ref old) = old_path
                        && new_path.as_deref() != Some(old.as_str())
                    {
                        let removed = remove_path_if_present(store, Path::new(old));
                        needs_dead_ref_prune |= removed;
                        changed |= removed;
                    }

                    if let Some(resolved) = self.resolve_allowed_entry(entry.frn, matcher) {
                        upsert_dir_entry(store, &resolved, created_ts);
                        changed = true;
                    } else if let Some(ref p) = new_path {
                        let removed = remove_path_if_present(store, Path::new(p));
                        needs_dead_ref_prune |= removed;
                        changed |= removed;
                        if old_path.is_none() && !self.is_ancestor_of_any_root_raw(p.as_str()) {
                            self.remove_single_node(entry.frn, &mut children);
                        }
                    }
                }
                UsnRecordEvent::Delete { frn } => {
                    if self.get_node(*frn).is_some() {
                        let old_path = self.resolve_raw_path(*frn);
                        needs_dead_ref_prune |= self.remove_dir_tracking(*frn, &mut children);
                        if let Some(path) = old_path {
                            changed |= remove_path_if_present(store, Path::new(&path));
                        }
                    } else if let Some(old_store_idx) = self.file_frn_to_store.remove(*frn) {
                        changed |= store.remove_file_by_index(old_store_idx as usize);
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

                    if !*is_dir {
                        // Leaf file rename/move: resolve old store slot in O(1), preserve created_ts.
                        if self.get_node(*frn).is_some() {
                            let old_dir_path = self.resolve_raw_path(*frn);
                            needs_dead_ref_prune |= self.remove_dir_tracking(*frn, &mut children);
                            if let Some(ref p) = old_dir_path {
                                changed |= remove_path_if_present(store, Path::new(p));
                            }
                        }
                        let untracked_parent = !is_root_frn(*frn)
                            && !is_root_frn(*parent_frn)
                            && !self.contains_frn(*parent_frn);
                        let old_idx = self.file_frn_to_store.remove(*frn);
                        let old_created = old_idx.and_then(|i| store.created_ts(i as usize));
                        if let Some(oi) = old_idx {
                            changed |= store.remove_file_by_index(oi as usize);
                        }
                        if untracked_parent {
                            continue;
                        }
                        if let Some(pid) = self.leaf_store_parent(
                            store,
                            *parent_frn,
                            name,
                            *is_hidden,
                            *is_system,
                            matcher,
                            &mut path_buf,
                        ) {
                            let new_idx = insert_leaf_file(
                                store,
                                pid,
                                name,
                                *is_hidden,
                                *is_system,
                                old_created,
                            );
                            if let Ok(slot) = u32::try_from(new_idx) {
                                self.file_frn_to_store.insert(*frn, slot);
                            }
                            changed = true;
                        }
                        continue;
                    }

                    // Directory rename.
                    let old_path = self.resolve_raw_path(*frn);
                    let old_parent = self.get_node(*frn).map(|n| n.parent_frn);
                    let was_dir = self.get_node(*frn).is_some();
                    let was_visible =
                        was_dir && self.resolve_allowed_entry(*frn, matcher).is_some();
                    let saved_leaves = match (&old_path, was_visible) {
                        (Some(p), true) => self.collect_subtree_leaves(store, p),
                        _ => Vec::new(),
                    };
                    if let Some(old_leaf) = self.file_frn_to_store.remove(*frn) {
                        changed |= store.remove_file_by_index(old_leaf as usize);
                    }
                    if let Some(path) = &old_path {
                        let removed = remove_path_if_present(store, Path::new(path));
                        needs_dead_ref_prune |= removed;
                        changed |= removed;
                    }

                    // Moving into an untracked/excluded parent removes the node subtree from tracking.
                    if !is_root_frn(*frn)
                        && !is_root_frn(*parent_frn)
                        && !self.contains_frn(*parent_frn)
                    {
                        needs_dead_ref_prune |= self.remove_dir_tracking(*frn, &mut children);
                        continue;
                    }

                    if !self.upsert_dir_node(*frn, *parent_frn, name, *is_hidden, *is_system) {
                        continue;
                    }
                    children.on_insert(old_parent, *frn, *parent_frn);

                    let (reindexed, removed) = self.reindex_subtree(
                        *frn,
                        was_visible,
                        &saved_leaves,
                        &mut children,
                        matcher,
                        store,
                    );
                    changed |= reindexed;
                    needs_dead_ref_prune |= removed;
                }
                UsnRecordEvent::BasicInfoChange(entry) => {
                    if entry.name.len() > u16::MAX as usize {
                        continue;
                    }
                    if !entry.is_dir {
                        if let Some(oi) = self.file_frn_to_store.get(entry.frn)
                            && let Some(fnode) = store.files().get(oi as usize)
                            && fnode.is_alive()
                            && !fnode.is_dir()
                            && fnode.is_hidden() == entry.is_hidden
                            && fnode.is_system() == entry.is_system
                            && store.pool_str(fnode.name_off, fnode.name_len) == entry.name
                            && self.get_node(entry.frn).is_none()
                            && self.leaf_parent_matches_store(store, entry.parent_frn, fnode.parent)
                        {
                            continue;
                        }
                        let old_created = self
                            .file_frn_to_store
                            .get(entry.frn)
                            .and_then(|i| store.created_ts(i as usize));
                        if self.get_node(entry.frn).is_some() {
                            let old_dir_path = self.resolve_raw_path(entry.frn);
                            needs_dead_ref_prune |=
                                self.remove_dir_tracking(entry.frn, &mut children);
                            if let Some(ref p) = old_dir_path {
                                changed |= remove_path_if_present(store, Path::new(p));
                            }
                        }
                        if let Some(old_idx) = self.file_frn_to_store.remove(entry.frn) {
                            changed |= store.remove_file_by_index(old_idx as usize);
                        }
                        if !is_root_frn(entry.frn)
                            && !is_root_frn(entry.parent_frn)
                            && !self.contains_frn(entry.parent_frn)
                        {
                            continue;
                        }
                        if let Some(pid) = self.leaf_store_parent(
                            store,
                            entry.parent_frn,
                            &entry.name,
                            entry.is_hidden,
                            entry.is_system,
                            matcher,
                            &mut path_buf,
                        ) {
                            let new_idx = insert_leaf_file(
                                store,
                                pid,
                                &entry.name,
                                entry.is_hidden,
                                entry.is_system,
                                old_created,
                            );
                            if let Ok(slot) = u32::try_from(new_idx) {
                                self.file_frn_to_store.insert(entry.frn, slot);
                            }
                            changed = true;
                        }
                        continue;
                    }

                    // Directory BasicInfoChange.
                    let new_flags = build_node_flags(true, entry.is_hidden, entry.is_system);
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
                            let removed = remove_path_if_present(store, Path::new(&old));
                            needs_dead_ref_prune |= removed;
                            changed |= removed;
                        }
                        needs_dead_ref_prune |= self.remove_dir_tracking(entry.frn, &mut children);
                        continue;
                    }

                    let old_path = self.resolve_raw_path(entry.frn);
                    let old_parent = self.get_node(entry.frn).map(|n| n.parent_frn);
                    let was_dir = self.get_node(entry.frn).is_some();
                    let was_visible =
                        was_dir && self.resolve_allowed_entry(entry.frn, matcher).is_some();
                    let saved_leaves = match (&old_path, was_visible) {
                        (Some(p), true) => self.collect_subtree_leaves(store, p),
                        _ => Vec::new(),
                    };
                    if let Some(old_leaf) = self.file_frn_to_store.remove(entry.frn) {
                        changed |= store.remove_file_by_index(old_leaf as usize);
                    }

                    if !self.upsert_dir_node(
                        entry.frn,
                        entry.parent_frn,
                        &entry.name,
                        entry.is_hidden,
                        entry.is_system,
                    ) {
                        continue;
                    }
                    children.on_insert(old_parent, entry.frn, entry.parent_frn);

                    let new_path = self.resolve_raw_path(entry.frn);
                    let path_moved = old_path.as_deref() != new_path.as_deref();
                    if path_moved && let Some(ref old) = old_path {
                        let removed = remove_path_if_present(store, Path::new(old));
                        needs_dead_ref_prune |= removed;
                        changed |= removed;
                    }

                    if let Some(ref p) = new_path {
                        let removed = remove_path_if_present(store, Path::new(p));
                        needs_dead_ref_prune |= removed;
                        changed |= removed;
                    }
                    let (reindexed, removed) = self.reindex_subtree(
                        entry.frn,
                        was_visible,
                        &saved_leaves,
                        &mut children,
                        matcher,
                        store,
                    );
                    changed |= reindexed;
                    needs_dead_ref_prune |= removed;
                }
            }
        }

        if needs_dead_ref_prune {
            self.prune_dead_store_refs(store);
        }
        changed
    }

    /// True until a fresh snapshot replaces this index. A journal rename carries
    /// only the directory record, never the children filtered out during BFS.
    pub fn needs_refresh(&self) -> bool {
        self.needs_refresh
    }

    /// Returns `true` when `frn` is currently tracked (directory node or leaf file FRN).
    pub fn contains_frn(&self, frn: u64) -> bool {
        self.dir_frn_to_idx.contains_key(&frn) || self.file_frn_to_store.get(frn).is_some()
    }

    /// Checks whether a journal batch could affect the indexed scope without reading the store.
    pub fn batch_might_touch_tracked(&self, events: &[UsnRecordEvent]) -> bool {
        let touches = |frn, parent_frn| {
            is_root_frn(frn)
                || is_root_frn(parent_frn)
                || self.contains_frn(frn)
                || self.contains_frn(parent_frn)
        };
        events.iter().any(|event| match event {
            UsnRecordEvent::Create(entry)
            | UsnRecordEvent::CreatedAt(entry, _)
            | UsnRecordEvent::BasicInfoChange(entry) => touches(entry.frn, entry.parent_frn),
            UsnRecordEvent::Rename {
                frn, parent_frn, ..
            } => touches(*frn, *parent_frn),
            UsnRecordEvent::Delete { frn } => self.contains_frn(*frn),
        })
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
        let &idx = self.dir_frn_to_idx.get(&frn)?;
        let node = self.nodes.get(idx as usize).copied()?;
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

    fn upsert_dir_node(
        &mut self,
        frn: u64,
        parent_frn: u64,
        name: &str,
        is_hidden: bool,
        is_system: bool,
    ) -> bool {
        let flags = build_node_flags(true, is_hidden, is_system);
        if let Some(&idx) = self.dir_frn_to_idx.get(&frn) {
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
        self.dir_frn_to_idx.insert(frn, idx);
        true
    }

    fn remove_single_node(&mut self, frn: u64, children: &mut ChildrenIndex) {
        if let Some(idx) = self.dir_frn_to_idx.remove(&frn) {
            let node = &mut self.nodes[idx as usize];
            let old_parent = node.parent_frn;
            node.alive = false;
            children.on_remove(old_parent, frn);
        }
    }

    fn remove_dir_tracking(&mut self, frn: u64, children: &mut ChildrenIndex) -> bool {
        if self.get_node(frn).is_none() {
            return false;
        }
        let to_remove = collect_descendant_frns(frn, children.ensure(&self.nodes));
        children.invalidate();
        for victim_frn in to_remove {
            self.remove_single_node(victim_frn, children);
        }
        true
    }

    fn created_ts(&self, frn: u64) -> Option<u64> {
        self.get_node(frn)
            .map(|node| node.created_ts)
            .filter(|ts| *ts != 0)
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

    /// Validates parent directory chain and leaf exclusion rules; returns `store` parent dir id.
    #[allow(clippy::too_many_arguments)]
    fn leaf_store_parent(
        &self,
        store: &mut IndexStore,
        parent_frn: u64,
        name: &str,
        is_hidden: bool,
        is_system: bool,
        matcher: &ExclusionMatcher,
        path_buf: &mut String,
    ) -> Option<u32> {
        if self.root_keys.is_empty() {
            return None;
        }
        path_buf.clear();
        path_buf.push_str(&self.volume_root);

        if !is_root_frn(parent_frn) {
            let chain = self.walk_ancestors(parent_frn)?;
            let depth = chain.len();
            for (pos, idx) in chain.into_iter().enumerate() {
                let node = self.nodes[idx as usize];
                if !node.is_dir() {
                    return None;
                }
                let seg = self.node_name(node);
                append_ntfs_segment(path_buf, seg);
                let norm_key = normalize_ci_key(path_buf.as_str());
                let is_explicit_root = self.is_explicit_root_key(&norm_key);
                let under_root = self.is_under_any_root_key(&norm_key);
                if pos + 1 < depth {
                    // 显式 root 之上的祖先尚未 under_root，只拼路径不跑排除规则（与 resolve_allowed_entry 一致）。
                    if under_root {
                        let excluded = if is_explicit_root {
                            matcher.should_exclude_root_dir(Path::new(path_buf.as_str()), seg)
                        } else {
                            matcher.should_exclude_child_dir(
                                Path::new(path_buf.as_str()),
                                seg,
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
                // 直接父目录本身必须在 root 范围内且未被排除。
                if !under_root {
                    return None;
                }
                let excluded = if is_explicit_root {
                    matcher.should_exclude_root_dir(Path::new(path_buf.as_str()), seg)
                } else {
                    matcher.should_exclude_child_dir(
                        Path::new(path_buf.as_str()),
                        seg,
                        node.is_hidden(),
                        node.is_system(),
                    )
                };
                if excluded {
                    return None;
                }
            }
        } else {
            let root_key = normalize_ci_key(&self.volume_root);
            if !self.is_under_any_root_key(&root_key) {
                return None;
            }
        }

        let parent_path_len = path_buf.len();
        append_ntfs_segment(path_buf, name);
        let full_norm = normalize_ci_key(path_buf);
        if !self.is_under_any_root_key(&full_norm) {
            return None;
        }
        let ext = extract_extension(name);
        if matcher.should_exclude_leaf_file(
            Path::new(path_buf),
            name,
            ext,
            UNKNOWN_SIZE_UPPER_BOUND,
            is_hidden,
            is_system,
        ) {
            return None;
        }
        let parent_path = path_buf[..parent_path_len].to_owned();
        Some(store.ensure_dir_chain(Path::new(&parent_path)))
    }

    fn leaf_parent_matches_store(
        &self,
        store: &IndexStore,
        parent_frn: u64,
        store_parent_id: u32,
    ) -> bool {
        let parent_path = if is_root_frn(parent_frn) {
            Some(self.volume_root.clone())
        } else {
            self.resolve_raw_path(parent_frn)
        };
        parent_path.and_then(|p| store.dir_id_by_path(&normalize_dir_key(&p)))
            == Some(store_parent_id)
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
            let &idx = self.dir_frn_to_idx.get(&cur)?;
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
        saved_leaves: &[LeafSubentry],
        children: &mut ChildrenIndex,
        matcher: &ExclusionMatcher,
        store: &mut IndexStore,
    ) -> (bool, bool) {
        let Some(root_entry) = self.resolve_allowed_entry(root_frn, matcher) else {
            return (false, false);
        };

        // Compact stores append folder/leaf slots in O(1) without `revive_file_index`.
        // Clear any still-alive subtree entries first so reindexing cannot duplicate
        // live `Folder` slots or lose `file_frn_to_store` targets mid-rebuild.
        let removed =
            !store.has_file_lookup() && remove_path_if_present(store, Path::new(&root_entry.path));

        store.upsert_entry_with_created(&root_entry, self.created_ts(root_frn));
        if !was_visible {
            self.needs_refresh = true;
            return (true, removed);
        }
        let children_by_parent = children.ensure(&self.nodes);
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        visited.insert(root_frn);
        queue.push_back(root_frn);

        // BFS visits parent directories strictly before child directories.
        while let Some(parent_frn) = queue.pop_front() {
            if let Some(child_list) = children_by_parent.get(&parent_frn) {
                for &child_frn in child_list {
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

        self.restore_subtree_leaves(store, &root_entry.path, saved_leaves, matcher);
        (true, removed)
    }

    fn collect_subtree_leaves(&self, store: &IndexStore, root_dir_path: &str) -> Vec<LeafSubentry> {
        let dir_count = store.dirs().len();
        let Some(root_dir_id) = store.dir_id_by_path(&normalize_dir_key(root_dir_path)) else {
            return Vec::new();
        };
        if (root_dir_id as usize) >= dir_count || !store.dirs()[root_dir_id as usize].alive {
            return Vec::new();
        }
        let mut first_child = vec![NO_PARENT; dir_count];
        let mut next_sibling = vec![NO_PARENT; dir_count];
        for (i, d) in store.dirs().iter().enumerate() {
            if !d.alive {
                continue;
            }
            let p = d.parent;
            if p != NO_PARENT && (p as usize) < dir_count && p as usize != i {
                next_sibling[i] = first_child[p as usize];
                first_child[p as usize] = i as u32;
            }
        }

        let mut rel_dirs: Vec<Option<String>> = vec![None; dir_count];
        rel_dirs[root_dir_id as usize] = Some(String::new());
        let mut q = VecDeque::from([root_dir_id]);
        while let Some(cur) = q.pop_front() {
            let parent_rel = rel_dirs[cur as usize].clone().unwrap_or_default();
            let mut c = first_child[cur as usize];
            while c != NO_PARENT {
                let cu = c as usize;
                let next = next_sibling[cu];
                if store.dirs()[cu].alive && rel_dirs[cu].is_none() {
                    let child_name =
                        store.pool_str(store.dirs()[cu].name_off, store.dirs()[cu].name_len);
                    let rel = if parent_rel.is_empty() {
                        child_name.to_owned()
                    } else {
                        let mut s = String::with_capacity(parent_rel.len() + 1 + child_name.len());
                        s.push_str(&parent_rel);
                        s.push('\\');
                        s.push_str(child_name);
                        s
                    };
                    rel_dirs[cu] = Some(rel);
                    q.push_back(c);
                }
                c = next;
            }
        }

        let mut out = Vec::new();
        for (frn, store_idx) in self.file_frn_to_store.entries() {
            let si = store_idx as usize;
            let Some(node) = store.files().get(si) else {
                continue;
            };
            if !node.is_alive() || node.is_dir() || node.parent == NO_PARENT {
                continue;
            }
            let Some(parent_rel) = rel_dirs.get(node.parent as usize).and_then(|r| r.as_ref())
            else {
                continue;
            };
            let name = store.pool_str(node.name_off, node.name_len);
            let rel_path = if parent_rel.is_empty() {
                name.to_owned()
            } else {
                let mut s = String::with_capacity(parent_rel.len() + 1 + name.len());
                s.push_str(parent_rel);
                s.push('\\');
                s.push_str(name);
                s
            };
            out.push(LeafSubentry {
                frn,
                rel_path,
                created_ts: store.created_ts(si),
                is_hidden: node.is_hidden(),
                is_system: node.is_system(),
            });
        }
        out
    }

    fn restore_subtree_leaves(
        &mut self,
        store: &mut IndexStore,
        new_root_path: &str,
        leaves: &[LeafSubentry],
        matcher: &ExclusionMatcher,
    ) {
        let mut full = String::new();
        for leaf in leaves {
            full.clear();
            full.push_str(new_root_path);
            append_ntfs_segment(&mut full, &leaf.rel_path);
            let Some(name) = leaf.rel_path.rsplit('\\').next().filter(|n| !n.is_empty()) else {
                continue;
            };
            let full_norm = normalize_ci_key(&full);
            if !self.is_under_any_root_key(&full_norm) {
                continue;
            }
            let ext = extract_extension(name);
            if matcher.should_exclude_leaf_file(
                Path::new(&full),
                name,
                ext,
                UNKNOWN_SIZE_UPPER_BOUND,
                leaf.is_hidden,
                leaf.is_system,
            ) {
                continue;
            }
            let parent_id = match Path::new(&full).parent() {
                Some(p) if !p.as_os_str().is_empty() => store.ensure_dir_chain(p),
                _ => NO_PARENT,
            };
            let cat = FileCategory::from_extension(ext, false);
            let new_idx = store.upsert_file_returning_index(
                parent_id,
                name,
                ext,
                cat,
                0,
                0,
                leaf.is_hidden,
                leaf.is_system,
                leaf.created_ts,
            );
            if let Ok(slot) = u32::try_from(new_idx) {
                self.file_frn_to_store.insert(leaf.frn, slot);
            }
        }
    }
}

#[derive(Default)]
struct ChildrenIndex(Option<HashMap<u64, Vec<u64>>>);

impl ChildrenIndex {
    fn ensure<'a>(&'a mut self, nodes: &[CompactUsnNode]) -> &'a HashMap<u64, Vec<u64>> {
        self.0.get_or_insert_with(|| {
            let mut map: HashMap<u64, Vec<u64>> = HashMap::new();
            for node in nodes {
                if node.alive && node.is_dir() && !is_root_frn(node.frn) {
                    map.entry(node.parent_frn).or_default().push(node.frn);
                }
            }
            map
        })
    }

    /// Drops the materialized child map so bulk removals stay linear and the next
    /// directory deletion/rename rebuilds it lazily from current alive nodes.
    fn invalidate(&mut self) {
        self.0 = None;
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

fn csr_children<'a>(
    parent_frn: u64,
    parent_to_bucket: &HashMap<u64, u32>,
    csr_offsets: &[u32],
    children_indices: &'a [u32],
) -> Option<&'a [u32]> {
    let &bucket = parent_to_bucket.get(&parent_bucket_key(parent_frn))?;
    let start = csr_offsets[bucket as usize] as usize;
    let end = csr_offsets[bucket as usize + 1] as usize;
    (start < end).then_some(&children_indices[start..end])
}

#[inline]
fn bitset_test_and_set(bits: &mut [u64], idx: usize) -> bool {
    let word = idx / 64;
    let mask = 1u64 << (idx % 64);
    if bits[word] & mask != 0 {
        true
    } else {
        bits[word] |= mask;
        false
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
) -> usize {
    let ext = if is_dir { "" } else { extract_extension(name) };
    let category = FileCategory::from_extension(ext, is_dir);
    if let Some(idx) = store.revive_file_index(parent_id, name, is_dir) {
        store.update_file_node(idx, ext, category, 0, 0, is_hidden, is_system);
        idx
    } else {
        store
            .insert_file_returning_index(parent_id, name, ext, category, 0, 0, is_hidden, is_system)
    }
}

fn insert_leaf_file(
    store: &mut IndexStore,
    parent_id: u32,
    name: &str,
    is_hidden: bool,
    is_system: bool,
    created_ts: Option<u64>,
) -> usize {
    let ext = extract_extension(name);
    let category = FileCategory::from_extension(ext, false);
    store.upsert_file_returning_index(
        parent_id, name, ext, category, 0, 0, is_hidden, is_system, created_ts,
    )
}

/// Inserts or updates a single directory `Folder` entry without touching its children.
/// On stores with `FileLookup` this delegates directly to `upsert_entry_with_created`.
/// On compact stores (where `upsert_file_returning_index` appends O(1) without reviving),
/// an already-live `Folder` slot at the same `(parent, name)` is updated in place so
/// repeated directory `Create` events never produce duplicate live entries.
fn upsert_dir_entry(store: &mut IndexStore, entry: &FileEntry, created_ts: Option<u64>) {
    if store.has_file_lookup() {
        store.upsert_entry_with_created(entry, created_ts);
        return;
    }
    let parent_id = if entry.parent_dir.is_empty() {
        NO_PARENT
    } else {
        match store.dir_id_by_path(&normalize_dir_key(&entry.parent_dir)) {
            Some(id) => id,
            None => {
                store.upsert_entry_with_created(entry, created_ts);
                return;
            }
        }
    };
    if let Some(idx) = store.find_file_index(parent_id, &entry.name, true) {
        store.update_file_node(
            idx,
            "",
            FileCategory::Folder,
            0,
            0,
            entry.is_hidden,
            entry.is_system,
        );
        store.set_created_ts(idx, created_ts);
    } else {
        store.upsert_entry_with_created(entry, created_ts);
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
    use nianova_platform::{UsnJournalCursor, UsnVolumeEntry};

    fn snapshot(drive: &str) -> UsnSnapshot {
        UsnSnapshot::from_entries(
            drive.into(),
            UsnJournalCursor {
                journal_id: 1,
                next_usn: 1,
            },
            vec![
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
        )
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
        snap.push_entry(dir.clone());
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
    fn leaf_events_keep_frn_refs_exact_without_a_global_prune() {
        let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
        for compact in [false, true] {
            let mut store = IndexStore::new();
            let mut index = UsnVolumeIndex::from_snapshot(
                snapshot(r"D:\"),
                &[PathBuf::from(r"D:\data")],
                &matcher,
                &mut store,
            );
            if compact {
                store.drop_file_lookup();
            }
            // An unrelated out-of-bounds reference would disappear if the full map were swept.
            let probe = 1000;
            index.file_frn_to_store.insert(probe, u32::MAX);
            let mut leaf = UsnVolumeEntry {
                frn: 12,
                parent_frn: 10,
                name: "created.txt".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false,
            };
            let rename = UsnRecordEvent::Rename {
                frn: leaf.frn,
                parent_frn: leaf.parent_frn,
                name: "renamed.txt".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false,
            };
            let create = UsnRecordEvent::Create(leaf.clone());
            leaf.name = "renamed.txt".into();
            leaf.is_hidden = true;
            for (event, expected) in [
                (create, Some("created.txt")),
                (rename, Some("renamed.txt")),
                (UsnRecordEvent::BasicInfoChange(leaf), Some("renamed.txt")),
                (UsnRecordEvent::Delete { frn: 12 }, None),
            ] {
                assert!(index.apply_events(&[event], &matcher, &mut store));
                assert_eq!(index.file_frn_to_store.get(probe), Some(u32::MAX));
                let actual = index.file_frn_to_store.get(12).map(|slot| {
                    let file = &store.files()[slot as usize];
                    assert!(file.is_alive());
                    store.pool_str(file.name_off, file.name_len)
                });
                assert_eq!(actual, expected);
                assert_eq!(store.file_count(), 1 + usize::from(expected.is_some()));
            }
            assert!(index.apply_events(
                &[UsnRecordEvent::Delete { frn: 10 }],
                &matcher,
                &mut store
            ));
            assert_eq!(index.file_frn_to_store.get(probe), None);
            assert_eq!(index.file_frn_to_store.get(11), None);
            assert_eq!(store.file_count(), 0);
        }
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
        let mut entry = {
            let rec = snapshot.records()[1];
            UsnVolumeEntry {
                frn: rec.frn,
                parent_frn: rec.parent_frn,
                name: snapshot.record_name(&rec).to_owned(),
                is_dir: rec.is_dir(),
                is_hidden: rec.is_hidden(),
                is_system: rec.is_system(),
            }
        };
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

#[cfg(test)]
mod phase_m1_usn_index_tests {
    use super::*;
    use crate::ExclusionConfig;
    use nianova_platform::{UsnJournalCursor, UsnVolumeEntry};

    fn entry(frn: u64, parent_frn: u64, name: &str, is_dir: bool) -> UsnVolumeEntry {
        UsnVolumeEntry {
            frn,
            parent_frn,
            name: name.into(),
            is_dir,
            is_hidden: false,
            is_system: false,
        }
    }

    fn snap(entries: Vec<UsnVolumeEntry>) -> UsnSnapshot {
        UsnSnapshot::from_entries(
            r"D:\".into(),
            UsnJournalCursor {
                journal_id: 3,
                next_usn: 77,
            },
            entries,
        )
    }

    #[test]
    fn usn_csr_handles_seq_root_cycles_self_parent_and_duplicate_dir_frn() {
        let root_seq = 0x000A_0000_0000_0005u64;
        let snap = snap(vec![
            entry(10, root_seq, "Work", true),
            entry(20, 10, "sub", true),
            entry(21, 20, "inside.txt", false),
            entry(50, 51, "cycle_a", true),
            entry(51, 50, "cycle_b", true),
            entry(52, 51, "orphan_in_cycle.txt", false),
            entry(60, 60, "self_parent", true),
            // Duplicate directory FRN 20 with a different name must not duplicate the directory.
            entry(20, 10, "sub_duplicate_name", true),
        ]);
        let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
        let mut store = IndexStore::new();
        let roots = [PathBuf::from(r"D:\Work")];
        let mut index = UsnVolumeIndex::from_snapshot(snap, &roots, &matcher, &mut store);

        assert!(index.contains_frn(10));
        assert!(index.contains_frn(20));
        assert!(index.contains_frn(21));
        assert!(!index.contains_frn(50));
        assert!(!index.contains_frn(51));
        assert!(!index.contains_frn(52));
        assert!(!index.contains_frn(60));
        assert_eq!(
            store.file_count(),
            1,
            "only inside.txt should be indexed as a regular file"
        );

        let names: Vec<String> = store
            .dirs()
            .iter()
            .filter(|d| d.alive)
            .map(|d| store.pool_str(d.name_off, d.name_len).to_owned())
            .collect();
        assert!(names.iter().any(|n| n == "sub"));
        assert!(!names.iter().any(|n| n == "sub_duplicate_name"));
        assert!(!names.iter().any(|n| n.contains("cycle")));

        let bytes_before = index.estimated_bytes();
        assert!(bytes_before > 0);
        index.shrink_to_fit();
        assert_eq!(index.estimated_bytes(), bytes_before);
    }

    #[test]
    fn usn_csr_duplicate_file_frn_must_not_create_orphan_store_files() {
        let snap = snap(vec![
            entry(10, 5, "Work", true),
            entry(30, 10, "first_name.txt", false),
            entry(30, 10, "second_name.txt", false),
        ]);
        let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
        let mut store = IndexStore::new();
        let roots = [PathBuf::from(r"D:\Work")];
        let mut index = UsnVolumeIndex::from_snapshot(snap, &roots, &matcher, &mut store);

        assert_eq!(
            store.file_count(),
            1,
            "two MFT records sharing FRN 30 produced two live files in IndexStore"
        );
        assert!(index.apply_events(&[UsnRecordEvent::Delete { frn: 30 }], &matcher, &mut store));
        assert_eq!(
            store.file_count(),
            0,
            "deleting FRN 30 left an orphaned file entry in IndexStore"
        );
    }

    #[test]
    fn usn_csr_triple_duplicate_file_frn_and_repeat_delete_leave_no_residue() {
        let snap = snap(vec![
            entry(10, 5, "Work", true),
            entry(30, 10, "v1.txt", false),
            entry(30, 10, "v2.txt", false),
            entry(30, 10, "v3.txt", false),
        ]);
        let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
        let mut store = IndexStore::new();
        let roots = [PathBuf::from(r"D:\Work")];
        let mut index = UsnVolumeIndex::from_snapshot(snap, &roots, &matcher, &mut store);

        assert_eq!(store.file_count(), 1);
        // Only the first record's name is tracked in the store.
        assert!(index.apply_events(&[UsnRecordEvent::Delete { frn: 30 }], &matcher, &mut store));
        assert_eq!(store.file_count(), 0);
        assert!(!index.contains_frn(30));
        // Repeated deletes and compaction are idempotent and never resurrect an orphan.
        index.apply_events(&[UsnRecordEvent::Delete { frn: 30 }], &matcher, &mut store);
        store.maybe_compact();
        assert_eq!(store.file_count(), 0);
        assert_eq!(
            store.len(),
            1,
            "only the root Folder entry may remain, got len={}",
            store.len()
        );
    }

    #[test]
    fn usn_apply_events_dir_delete_children_invalidate_and_double_delete() {
        let snap = snap(vec![
            entry(10, 5, "Work", true),
            entry(11, 10, "A", true),
            entry(12, 10, "B", true),
            entry(13, 11, "A1", true),
            entry(14, 10, "M", true),
            entry(20, 11, "f1.txt", false),
            entry(21, 13, "f2.txt", false),
            entry(22, 12, "f3.txt", false),
            entry(23, 14, "f4.txt", false),
        ]);
        let matcher = ExclusionMatcher::compile(&ExclusionConfig::default()).unwrap();
        let mut store = IndexStore::new();
        let roots = [PathBuf::from(r"D:\Work")];
        let mut index = UsnVolumeIndex::from_snapshot(snap, &roots, &matcher, &mut store);
        assert_eq!(store.file_count(), 4);
        let initial_bytes = index.estimated_bytes();
        assert!(initial_bytes > 0);

        // Single batch exercises: lazy ChildrenIndex build, bulk invalidate, reuse/rebuild,
        // move-to-untracked subtree cleanup, and repeated second deletes.
        let events = vec![
            UsnRecordEvent::Delete { frn: 11 },
            UsnRecordEvent::Delete { frn: 11 }, // second delete of already removed subtree
            // Create under deleted parent 11 must be ignored.
            UsnRecordEvent::Create(entry(25, 11, "under_dead.txt", false)),
            // Move 14 to untracked parent 9999 -> subtree dropped from tracking.
            UsnRecordEvent::Rename {
                frn: 14,
                parent_frn: 9999,
                name: "M_moved".into(),
                is_dir: true,
                is_hidden: false,
                is_system: false,
            },
            UsnRecordEvent::Delete { frn: 14 }, // second delete after untracked move
            UsnRecordEvent::Delete { frn: 12 },
        ];
        assert!(index.apply_events(&events, &matcher, &mut store));
        assert_eq!(store.file_count(), 0, "all tracked files should be removed");
        for frn in [11, 12, 13, 14, 20, 21, 22, 23] {
            assert!(
                !index.contains_frn(frn),
                "FRN {frn} should not remain tracked"
            );
        }
        assert!(!index.contains_frn(25));
        assert!(index.estimated_bytes() > 0);
        index.shrink_to_fit();
        assert!(store.prune(&matcher) == 0);
    }
}

#[cfg(test)]
mod phase_m2_usn_tests {
    use super::*;
    use crate::exclusion::{ExclusionConfig, ExclusionRule, ExclusionRuleKind};
    use nianova_ext_sdk::FileCategory;
    use nianova_platform::UsnJournalCursor;
    use nianova_platform::UsnVolumeEntry;
    use std::collections::BTreeMap;

    #[test]
    fn m2_flat_frn_map_tombstone_insert_does_not_duplicate_existing_key() {
        let mut map = FlatFrnMap::default();
        map.rehash(64);
        // Find three keys colliding in bucket 7.
        let mut keys = Vec::new();
        for k in 1000u64..100_000 {
            if FlatFrnMap::hash_key(k) & 63 == 7 {
                keys.push(k);
                if keys.len() == 3 {
                    break;
                }
            }
        }
        let (k1, k2, k3) = (keys[0], keys[1], keys[2]);
        map.insert(k1, 11);
        map.insert(k2, 22);
        map.insert(k3, 33);
        assert_eq!(map.get(k2), Some(22));
        // Remove k1 so its bucket becomes FRN_TOMBSTONE before k2.
        assert_eq!(map.remove(k1), Some(11));
        assert_eq!(map.get(k2), Some(22));
        // Re-insert/update existing k2 while tombstone sits earlier in probe chain.
        map.insert(k2, 222);
        assert_eq!(map.get(k2), Some(222));
        assert_eq!(
            map.len(),
            2,
            "FlatFrnMap.len() must equal distinct key count"
        );
        // Removing k2 once must remove it completely (no stale duplicate left behind).
        assert_eq!(map.remove(k2), Some(222));
        assert_eq!(
            map.get(k2),
            None,
            "deleted FRN resurrected from duplicate entry"
        );
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(k3), Some(33));
    }

    #[test]
    fn m2_flat_frn_map_rehash_and_shrink_keep_exact_len_and_bounded_capacity() {
        let mut map = FlatFrnMap::default();
        for k in 1..=10_000u64 {
            map.insert(k * 13, k as u32);
            assert_eq!(map.len(), k as usize, "len() drifted at insert {k}");
            assert_eq!(map.get(k * 13), Some(k as u32));
        }
        map.shrink_to_fit();
        assert_eq!(map.len(), 10_000, "shrink_to_fit changed logical len");
        assert_eq!(map.entries().count(), 10_000);
        assert!(
            map.keys.capacity() <= 20_000,
            "keys over-allocated: {}",
            map.keys.capacity()
        );
    }

    #[derive(Clone, Debug)]
    struct ModelNode {
        parent_frn: u64,
        name: String,
        is_dir: bool,
        hidden: bool,
        system: bool,
        created_ts: Option<u64>,
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % (n as u64)) as usize
        }
    }

    fn make_matcher() -> ExclusionMatcher {
        ExclusionMatcher::compile(&ExclusionConfig {
            rules: vec![
                ExclusionRule {
                    id: "d_excl".into(),
                    kind: ExclusionRuleKind::GlobPattern,
                    pattern: "excl_dir".into(),
                    enabled: true,
                    source_pack: None,
                },
                ExclusionRule {
                    id: "e_tmp".into(),
                    kind: ExclusionRuleKind::Extension,
                    pattern: "tmp".into(),
                    enabled: true,
                    source_pack: None,
                },
            ],
            exclude_hidden: true,
            exclude_system: false,
            max_file_size_bytes: None,
        })
        .unwrap()
    }

    fn mk_entry(
        frn: u64,
        parent_frn: u64,
        name: &str,
        is_dir: bool,
        hidden: bool,
    ) -> UsnVolumeEntry {
        UsnVolumeEntry {
            frn,
            parent_frn,
            name: name.into(),
            is_dir,
            is_hidden: hidden,
            is_system: false,
        }
    }

    fn model_snapshot(model: &BTreeMap<u64, ModelNode>) -> UsnSnapshot {
        let entries = model
            .iter()
            .map(|(&frn, m)| UsnVolumeEntry {
                frn,
                parent_frn: m.parent_frn,
                name: m.name.clone(),
                is_dir: m.is_dir,
                is_hidden: m.hidden,
                is_system: m.system,
            })
            .collect();
        UsnSnapshot::from_entries(
            r"D:\".into(),
            UsnJournalCursor {
                journal_id: 1,
                next_usn: 999_999,
            },
            entries,
        )
    }

    fn is_descendant_or_self(model: &BTreeMap<u64, ModelNode>, candidate: u64, root: u64) -> bool {
        let mut cur = candidate;
        let mut guard = 0;
        loop {
            if cur == root {
                return true;
            }
            if is_root_frn(cur) || guard > 512 {
                return false;
            }
            match model.get(&cur) {
                Some(n) => cur = n.parent_frn,
                None => return false,
            }
            guard += 1;
        }
    }

    fn expected_visible_leaves(
        model: &BTreeMap<u64, ModelNode>,
        roots: &[PathBuf],
        matcher: &ExclusionMatcher,
        volume_root: &str,
    ) -> BTreeMap<String, (u64, Option<u64>)> {
        let root_keys: Vec<String> = roots
            .iter()
            .map(|r| normalize_dir_key(&r.to_string_lossy()).to_lowercase())
            .collect();
        let vol_key = normalize_dir_key(volume_root).to_lowercase();
        let is_under = |k: &str| {
            root_keys.iter().any(|rk| {
                k == rk
                    || k.strip_prefix(rk.as_str())
                        .is_some_and(|rest| rk.ends_with('/') || rest.starts_with('/'))
            })
        };
        let mut out = BTreeMap::new();
        for (&frn, m) in model {
            if m.is_dir {
                continue;
            }
            // Collect ancestor chain up to NTFS root.
            let mut chain = Vec::new();
            let mut cur = m.parent_frn;
            let mut ok = true;
            while !is_root_frn(cur) {
                if chain.len() > 256 {
                    ok = false;
                    break;
                }
                match model.get(&cur) {
                    Some(n) if n.is_dir => {
                        chain.push((cur, n));
                        cur = n.parent_frn;
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            chain.reverse();
            let mut full = volume_root.to_string();
            if !vol_key.ends_with('/') {
                // volume_root is D:\
            }
            let mut path_ok = true;
            for (_, anc) in chain {
                append_ntfs_segment(&mut full, &anc.name);
                let nk = normalize_dir_key(&full).to_lowercase();
                if !is_under(&nk) {
                    path_ok = false;
                    break;
                }
                let is_explicit = root_keys.iter().any(|rk| rk == &nk);
                let excluded = if is_explicit {
                    matcher.should_exclude_root_dir(Path::new(&full), &anc.name)
                } else {
                    matcher.should_exclude_child_dir(
                        Path::new(&full),
                        &anc.name,
                        anc.hidden,
                        anc.system,
                    )
                };
                if excluded {
                    path_ok = false;
                    break;
                }
            }
            if !path_ok {
                continue;
            }
            append_ntfs_segment(&mut full, &m.name);
            if !is_under(&normalize_dir_key(&full).to_lowercase()) {
                continue;
            }
            let ext = extract_extension(&m.name);
            if matcher.should_exclude_leaf_file(
                Path::new(&full),
                &m.name,
                ext,
                UNKNOWN_SIZE_UPPER_BOUND,
                m.hidden,
                m.system,
            ) {
                continue;
            }
            out.insert(normalize_dir_key(&full).to_lowercase(), (frn, m.created_ts));
        }
        out
    }

    fn verify_usn_store_consistency(
        label: &str,
        usn: &UsnVolumeIndex,
        store: &IndexStore,
        model: &BTreeMap<u64, ModelNode>,
        roots: &[PathBuf],
        matcher: &ExclusionMatcher,
    ) {
        let expected = expected_visible_leaves(model, roots, matcher, usn.volume_root());
        let mut actual_by_path = HashMap::new();
        let mut alive_regular_count = 0usize;
        for (idx, f) in store.files().iter().enumerate() {
            if !f.is_alive() || f.is_dir() {
                continue;
            }
            alive_regular_count += 1;
            let full = store.materialize_entry(idx).path;
            let key = normalize_dir_key(&full).to_lowercase();
            assert!(
                actual_by_path.insert(key.clone(), idx).is_none(),
                "{label}: duplicate alive regular file path {key}"
            );
        }
        assert_eq!(
            store.file_count(),
            alive_regular_count,
            "{label}: file_count mismatch"
        );

        // Compare store regular files to expected visible leaves.
        assert_eq!(
            actual_by_path.len(),
            expected.len(),
            "{label}: alive regular file count differs from golden model; missing={:?} extra={:?}",
            expected
                .keys()
                .filter(|k| !actual_by_path.contains_key(*k))
                .take(5)
                .collect::<Vec<_>>(),
            actual_by_path
                .keys()
                .filter(|k| !expected.contains_key(*k))
                .take(5)
                .collect::<Vec<_>>(),
        );
        for (key, (_frn, _expected_created)) in &expected {
            let &idx = actual_by_path
                .get(key)
                .unwrap_or_else(|| panic!("{label}: missing {key}"));
            assert!(store.is_file_alive(idx));
        }

        // Verify FlatFrnMap mappings: bijective to alive non-dir slots matching expected FRN.
        let mut mapped_store_indices = std::collections::HashSet::new();
        let mut mapped_count = 0usize;
        for (frn, store_idx) in usn.file_frn_to_store.entries() {
            mapped_count += 1;
            assert!(
                mapped_store_indices.insert(store_idx),
                "{label}: two FRNs map to same store_idx {store_idx}"
            );
            let node = store.files().get(store_idx as usize).unwrap_or_else(|| {
                panic!("{label}: FRN {frn} maps to out-of-bounds store_idx {store_idx}")
            });
            assert!(
                node.is_alive() && !node.is_dir(),
                "{label}: FRN {frn} maps to dead or dir slot {store_idx}"
            );
            let key =
                normalize_dir_key(&store.materialize_entry(store_idx as usize).path).to_lowercase();
            let (expected_frn, _) = expected.get(&key).unwrap_or_else(|| {
                panic!(
                    "{label}: FRN {frn} maps to store_idx {store_idx} with unexpected path {key}"
                )
            });
            assert_eq!(
                *expected_frn, frn,
                "{label}: store_idx {store_idx} owned by wrong FRN"
            );
            assert!(usn.contains_frn(frn));
        }
        assert_eq!(
            mapped_count,
            expected.len(),
            "{label}: file_frn_to_store size mismatch"
        );
        assert_eq!(
            mapped_count, alive_regular_count,
            "{label}: file_frn_to_store vs store size mismatch"
        );
    }

    #[test]
    fn m2_3_usn_random_stress_golden_model_with_prune_and_compact_remap() {
        for seed in [11u64, 42, 777] {
            let matcher = make_matcher();
            let roots = vec![PathBuf::from(r"D:\Work"), PathBuf::from(r"D:\Docs")];
            let mut model: BTreeMap<u64, ModelNode> = BTreeMap::new();
            let init = vec![
                (10u64, 5u64, "Work", true, false),
                (20, 5, "Docs", true, false),
                (11, 10, "subA", true, false),
                (12, 10, "subB", true, false),
                (13, 10, "excl_dir", true, false),
                (21, 20, "nested", true, false),
                (30, 5, "outside", true, false),
                (31, 30, "hidden_note.txt", false, true),
                (40, 11, "alpha.rs", false, false),
                (41, 11, "beta.tmp", false, false),
                (42, 12, "gamma.txt", false, false),
                (43, 13, "inside_excl.txt", false, false),
                (44, 21, "delta.md", false, false),
                (45, 5, "root_file.txt", false, false),
            ];
            for (frn, p, name, is_dir, hidden) in init {
                model.insert(
                    frn,
                    ModelNode {
                        parent_frn: p,
                        name: name.into(),
                        is_dir,
                        hidden,
                        system: false,
                        created_ts: None,
                    },
                );
            }
            let mut store = IndexStore::new();
            let mut usn =
                UsnVolumeIndex::from_snapshot(model_snapshot(&model), &roots, &matcher, &mut store);
            let mut rng = Rng(seed);
            let mut next_frn = 1000u64;
            let dir_names = ["subC", "subD", "excl_dir", "newdir", "资料夹", "DirX"];
            let file_names = [
                "doc.txt",
                "note.md",
                "code.rs",
                "pic.png",
                "cache.tmp",
                "test_文档.txt",
                "app.rs",
            ];

            for round in 0..400usize {
                let mut events = Vec::new();
                let n_events = 1 + rng.below(5);
                for _ in 0..n_events {
                    let op = rng.below(10);
                    let dir_frns: Vec<u64> = model
                        .iter()
                        .filter(|(_, m)| m.is_dir)
                        .map(|(&f, _)| f)
                        .collect();
                    let all_frns: Vec<u64> = model.keys().copied().collect();
                    match op {
                        0..=2 => {
                            // Create or CreatedAt file under an existing parent (or root 5).
                            let parent_choices: Vec<u64> = std::iter::once(5u64)
                                .chain(dir_frns.iter().copied())
                                .collect();
                            let parent = parent_choices[rng.below(parent_choices.len())];
                            let is_dir = op == 0 && rng.below(4) == 0;
                            let name = if is_dir {
                                format!("{}{}", dir_names[rng.below(dir_names.len())], rng.below(6))
                            } else {
                                format!("{}_{}", next_frn, file_names[rng.below(file_names.len())])
                            };
                            let frn = next_frn;
                            next_frn += 1;
                            let hidden = rng.below(5) == 0;
                            let e = mk_entry(frn, parent, &name, is_dir, hidden);
                            if !is_dir && rng.below(2) == 0 {
                                let ts = 1_700_000_000u64 + (rng.below(50_000) as u64);
                                events.push(UsnRecordEvent::CreatedAt(e, ts));
                                model.insert(
                                    frn,
                                    ModelNode {
                                        parent_frn: parent,
                                        name,
                                        is_dir,
                                        hidden,
                                        system: false,
                                        created_ts: Some(ts),
                                    },
                                );
                            } else {
                                events.push(UsnRecordEvent::Create(e));
                                model.insert(
                                    frn,
                                    ModelNode {
                                        parent_frn: parent,
                                        name,
                                        is_dir,
                                        hidden,
                                        system: false,
                                        created_ts: None,
                                    },
                                );
                            }
                        }
                        3 | 4 => {
                            if !all_frns.is_empty() {
                                let victim = all_frns[rng.below(all_frns.len())];
                                events.push(UsnRecordEvent::Delete { frn: victim });
                                let to_del: Vec<u64> = model
                                    .keys()
                                    .filter(|&&f| is_descendant_or_self(&model, f, victim))
                                    .copied()
                                    .collect();
                                for f in to_del {
                                    model.remove(&f);
                                }
                            }
                        }
                        5..=7 => {
                            if !all_frns.is_empty() {
                                let frn = all_frns[rng.below(all_frns.len())];
                                let m = model[&frn].clone();
                                let parent_choices: Vec<u64> = std::iter::once(5u64)
                                    .chain(dir_frns.iter().copied().filter(|&d| {
                                        d != frn && !is_descendant_or_self(&model, d, frn)
                                    }))
                                    .collect();
                                let new_parent = parent_choices[rng.below(parent_choices.len())];
                                let new_name = if m.is_dir {
                                    format!("ren_{}", rng.below(12))
                                } else {
                                    format!("mv_{}.txt", rng.below(40))
                                };
                                // Occasionally move into/out of excl_dir or toggle hidden via BasicInfoChange.
                                events.push(UsnRecordEvent::Rename {
                                    frn,
                                    parent_frn: new_parent,
                                    name: new_name.clone(),
                                    is_dir: m.is_dir,
                                    is_hidden: m.hidden,
                                    is_system: false,
                                });
                                model.insert(
                                    frn,
                                    ModelNode {
                                        parent_frn: new_parent,
                                        name: new_name,
                                        ..m
                                    },
                                );
                            }
                        }
                        _ => {
                            if !all_frns.is_empty() {
                                let frn = all_frns[rng.below(all_frns.len())];
                                let m = model[&frn].clone();
                                let hidden = !m.hidden;
                                events.push(UsnRecordEvent::BasicInfoChange(mk_entry(
                                    frn,
                                    m.parent_frn,
                                    &m.name,
                                    m.is_dir,
                                    hidden,
                                )));
                                model.insert(frn, ModelNode { hidden, ..m });
                            }
                        }
                    }
                }
                usn.apply_events(&events, &matcher, &mut store);
                let label = format!("seed={seed} round={round}");

                if usn.needs_refresh {
                    store = IndexStore::new();
                    usn = UsnVolumeIndex::from_snapshot(
                        model_snapshot(&model),
                        &roots,
                        &matcher,
                        &mut store,
                    );
                    verify_usn_store_consistency(
                        &format!("{label} post-refresh"),
                        &usn,
                        &store,
                        &model,
                        &roots,
                        &matcher,
                    );
                    continue;
                }

                if round % 3 == 0 {
                    let before_ts: std::collections::BTreeMap<String, Option<u64>> = (0..store
                        .files()
                        .len())
                        .filter(|&i| store.is_file_alive(i) && !store.files()[i].is_dir())
                        .map(|i| {
                            (
                                normalize_dir_key(&store.materialize_entry(i).path).to_lowercase(),
                                store.created_ts(i),
                            )
                        })
                        .collect();
                    store.prune_no_compact(&matcher);
                    // Trigger remap via forced full compaction on even multiples, maybe_compact on others.
                    if round % 6 == 0 {
                        let remap = store.compact_in_place_with_remap();
                        usn.remap_store_indices(&remap);
                    } else if let Some(remap) = store.maybe_compact_with_remap() {
                        usn.remap_store_indices(&remap);
                    }
                    usn.prune_dead_store_refs(&store);
                    store.shrink_to_fit();
                    // Every surviving pre-prune alive file must keep its exact created_ts via remap.
                    for (path, ts) in &before_ts {
                        let found = (0..store.files().len()).find(|&i| {
                            store.is_file_alive(i)
                                && normalize_dir_key(&store.materialize_entry(i).path)
                                    .to_lowercase()
                                    == *path
                        });
                        if let Some(i) = found {
                            assert_eq!(
                                store.created_ts(i),
                                *ts,
                                "{label}: created_ts lost across prune/compact for {path}"
                            );
                        }
                    }
                }
                verify_usn_store_consistency(&label, &usn, &store, &model, &roots, &matcher);
            }
        }
    }

    #[test]
    fn m2_3_two_volume_absorb_and_remap_then_independent_events_no_cross_talk() {
        let matcher = make_matcher();
        let roots1 = vec![PathBuf::from(r"V:\data")];
        let roots2 = vec![PathBuf::from(r"W:\docs")];

        let mut vol_store1 = IndexStore::new();
        let mut usn1 = UsnVolumeIndex::from_snapshot(
            UsnSnapshot::from_entries(
                r"V:\".into(),
                UsnJournalCursor {
                    journal_id: 1,
                    next_usn: 1,
                },
                vec![
                    mk_entry(10, 5, "data", true, false),
                    mk_entry(11, 10, "sub", true, false),
                    mk_entry(12, 10, "v_one.txt", false, false),
                    mk_entry(13, 11, "v_two.txt", false, false),
                    mk_entry(14, 11, "v_three.txt", false, false),
                ],
            ),
            &roots1,
            &matcher,
            &mut vol_store1,
        );
        let mut vol_store2 = IndexStore::new();
        let mut usn2 = UsnVolumeIndex::from_snapshot(
            UsnSnapshot::from_entries(
                r"W:\".into(),
                UsnJournalCursor {
                    journal_id: 1,
                    next_usn: 1,
                },
                vec![
                    mk_entry(10, 5, "docs", true, false),
                    mk_entry(11, 10, "sub", true, false),
                    mk_entry(12, 10, "w_one.txt", false, false),
                    mk_entry(13, 11, "w_two.txt", false, false),
                ],
            ),
            &roots2,
            &matcher,
            &mut vol_store2,
        );
        assert_eq!(vol_store1.file_count(), 3);
        assert_eq!(vol_store2.file_count(), 2);

        let mut main = IndexStore::new();
        // Pre-fill some entries so indices shift and tombstones exist before absorb.
        let pre_parent = main.insert_dir(NO_PARENT, "Q:\\other", false, false);
        for i in 0..10 {
            main.insert_file_returning_index(
                pre_parent,
                &format!("pre_{i}.txt"),
                "txt",
                FileCategory::Document,
                1,
                2,
                false,
                false,
            );
        }
        for i in 0..5 {
            main.remove_file_by_index(main.len().min(i));
        }
        let r1 = main.absorb_from_with_remap(&vol_store1);
        usn1.remap_store_indices(&r1);
        let r2 = main.absorb_from_with_remap(&vol_store2);
        usn2.remap_store_indices(&r2);
        let cr = main.compact_in_place_with_remap();
        usn1.remap_store_indices(&cr);
        usn2.remap_store_indices(&cr);
        usn1.prune_dead_store_refs(&main);
        usn2.prune_dead_store_refs(&main);

        let check_both =
            |label: &str, usn1: &UsnVolumeIndex, usn2: &UsnVolumeIndex, main: &IndexStore| {
                for (frn, si) in usn1.file_frn_to_store.entries() {
                    assert!(
                        main.is_file_alive(si as usize),
                        "{label}: usn1 dead slot {si}"
                    );
                    let p = main.materialize_entry(si as usize).path.to_lowercase();
                    assert!(
                        p.starts_with("v:\\data\\"),
                        "{label}: usn1 frn {frn} points to {p}"
                    );
                }
                for (frn, si) in usn2.file_frn_to_store.entries() {
                    assert!(
                        main.is_file_alive(si as usize),
                        "{label}: usn2 dead slot {si}"
                    );
                    let p = main.materialize_entry(si as usize).path.to_lowercase();
                    assert!(
                        p.starts_with("w:\\docs\\"),
                        "{label}: usn2 frn {frn} points to {p}"
                    );
                }
            };
        check_both("after absorb", &usn1, &usn2, &main);

        // Delete and Rename on volume 1 must not disturb volume 2's mappings.
        usn1.apply_events(&[UsnRecordEvent::Delete { frn: 12 }], &matcher, &mut main);
        usn1.apply_events(
            &[UsnRecordEvent::Rename {
                frn: 13,
                parent_frn: 10,
                name: "moved_v.txt".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false,
            }],
            &matcher,
            &mut main,
        );
        check_both("after usn1 events", &usn1, &usn2, &main);
        assert!(!usn1.contains_frn(12));
        assert_eq!(usn2.file_frn_to_store.entries().count(), 2);

        // Volume 2 events must not disturb volume 1.
        usn2.apply_events(&[UsnRecordEvent::Delete { frn: 11 }], &matcher, &mut main); // deletes sub + w_two.txt
        usn2.apply_events(
            &[UsnRecordEvent::Create(mk_entry(
                50,
                10,
                "new_w.txt",
                false,
                false,
            ))],
            &matcher,
            &mut main,
        );
        check_both("after usn2 events", &usn1, &usn2, &main);
        let alive_paths: Vec<String> = (0..main.files().len())
            .filter(|&i| main.is_file_alive(i) && !main.files()[i].is_dir())
            .map(|i| main.materialize_entry(i).path)
            .collect();
        assert!(
            alive_paths.iter().any(|p| p.contains("moved_v.txt")),
            "{alive_paths:?}"
        );
        assert!(
            alive_paths.iter().any(|p| p.contains("new_w.txt")),
            "{alive_paths:?}"
        );
        assert!(
            !alive_paths
                .iter()
                .any(|p| p.contains("v_one.txt") || p.contains("w_two.txt")),
            "{alive_paths:?}"
        );
        assert!(usn1.contains_frn(13));
    }

    #[test]
    fn m2_retest_flat_frn_map_tombstone_dense_random_rehash_shrink_model() {
        use std::collections::HashMap;
        let mut map = FlatFrnMap::default();
        let mut model: HashMap<u64, u32> = HashMap::new();
        let mut rng_state = 0x1234_5678_9abc_def0u64;
        let mut rand = || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            rng_state
        };

        // Pre-generate clustered keys that collide into a small set of initial buckets to create dense tombstones.
        let mut bucket_pool: Vec<u64> = Vec::with_capacity(512);
        for k in 1_000u64..200_000 {
            if FlatFrnMap::hash_key(k) & 31 < 8 {
                bucket_pool.push(k);
                if bucket_pool.len() == 512 {
                    break;
                }
            }
        }
        let pool_len = bucket_pool.len();

        for step in 0..30_000usize {
            let k = bucket_pool[(rand() as usize) % pool_len];
            let op = rand() % 100;
            if op < 42 {
                let v = (rand() % 1_000_000) as u32;
                map.insert(k, v);
                model.insert(k, v);
            } else if op < 80 {
                let got = map.remove(k);
                let exp = model.remove(&k);
                assert_eq!(got, exp, "remove mismatch at step {step} key {k}");
            } else if op < 88 {
                // Random rehash preserving at least 2x headroom (never under-sized in production).
                let cap = (map.len() * 2).max(16).next_power_of_two();
                map.rehash(cap);
            } else if op < 93 {
                map.shrink_to_fit();
            } else if op < 97 {
                let mod_v = (rand() % 3) as u32;
                map.retain(|v| v % 3 != mod_v);
                model.retain(|_, v| *v % 3 != mod_v);
            } else {
                let max_old = model.values().copied().max().unwrap_or(0) as usize + 2;
                let remap: Vec<u32> = (0..max_old)
                    .map(|i| {
                        if (i * 7) % 5 == 0 {
                            u32::MAX
                        } else {
                            (i * 13 % 50_000) as u32
                        }
                    })
                    .collect();
                map.remap_values(&remap);
                let mut new_model = HashMap::new();
                for (&key, &v) in &model {
                    let nv = remap.get(v as usize).copied().unwrap_or(u32::MAX);
                    if nv != u32::MAX {
                        new_model.insert(key, nv);
                    }
                }
                model = new_model;
            }

            // Verify structural counters on every step.
            let non_empty_slots = map.keys.iter().filter(|&&kk| kk != FRN_EMPTY).count();
            let live_slots = map
                .keys
                .iter()
                .filter(|&&kk| kk != FRN_EMPTY && kk != FRN_TOMBSTONE)
                .count();
            assert_eq!(
                map.used, non_empty_slots,
                "used counter mismatch at step {step}"
            );
            assert_eq!(
                map.len(),
                live_slots,
                "len vs live slots mismatch at step {step}"
            );
            assert_eq!(
                map.len(),
                model.len(),
                "logical len mismatch at step {step}"
            );
            assert_eq!(
                map.entries().count(),
                model.len(),
                "iterator count mismatch at step {step}"
            );
            assert_eq!(
                map.get(k),
                model.get(&k).copied(),
                "spot get mismatch at step {step}"
            );

            if step % 500 == 0 {
                for (&key, &val) in &model {
                    assert_eq!(
                        map.get(key),
                        Some(val),
                        "full model mismatch at step {step}"
                    );
                }
            }
        }
        for (&key, &val) in &model {
            assert_eq!(map.get(key), Some(val));
        }
    }

    #[test]
    fn m2_retest_nested_root_subdir_leaf_delete_rename_and_subtree_ops() {
        let matcher = ExclusionMatcher::compile(&ExclusionConfig {
            exclude_hidden: true,
            ..ExclusionConfig::default()
        })
        .unwrap();
        let roots = [PathBuf::from(r"D:\node_modules\tool")];
        let mut store = IndexStore::new();
        let mut usn = UsnVolumeIndex::from_snapshot(
            UsnSnapshot::from_entries(
                r"D:\".into(),
                UsnJournalCursor {
                    journal_id: 1,
                    next_usn: 100,
                },
                vec![
                    mk_entry(10, 5, "node_modules", true, false),
                    mk_entry(11, 10, "tool", true, false),
                    mk_entry(12, 11, "src", true, false),
                    mk_entry(13, 11, "tests", true, false),
                    mk_entry(14, 5, "outside_dir", true, false),
                    mk_entry(100, 12, "a.rs", false, false),
                    mk_entry(101, 12, "b.rs", false, false),
                    mk_entry(102, 13, "t1.rs", false, false),
                    mk_entry(103, 14, "incoming.txt", false, false),
                ],
            ),
            &roots,
            &matcher,
            &mut store,
        );

        let has_path = |store: &IndexStore, expected_suffix: &str| -> bool {
            (0..store.files().len()).any(|i| {
                store.is_file_alive(i)
                    && !store.files()[i].is_dir()
                    && store
                        .materialize_entry(i)
                        .path
                        .replace('/', "\\")
                        .eq_ignore_ascii_case(expected_suffix)
            })
        };
        let check_frn_bijection = |usn: &UsnVolumeIndex, store: &IndexStore| {
            let mapped: Vec<u32> = usn.file_frn_to_store.entries().map(|(_, si)| si).collect();
            for &si in &mapped {
                assert!(store.is_file_alive(si as usize), "dangling store_idx {si}");
            }
            let uniq: std::collections::HashSet<u32> = mapped.iter().copied().collect();
            assert_eq!(
                uniq.len(),
                mapped.len(),
                "two FRNs mapped to same store slot"
            );
            assert_eq!(
                mapped.len(),
                store.file_count(),
                "map len vs file_count mismatch"
            );
        };

        assert_eq!(store.file_count(), 3);
        check_frn_bijection(&usn, &store);

        // 1. Cross-subdir leaf Rename: src/a.rs -> tests/a_moved.rs
        assert!(usn.apply_events(
            &[UsnRecordEvent::Rename {
                frn: 100,
                parent_frn: 13,
                name: "a_moved.rs".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false
            }],
            &matcher,
            &mut store,
        ));
        assert!(has_path(&store, r"D:\node_modules\tool\tests\a_moved.rs"));
        assert!(!has_path(&store, r"D:\node_modules\tool\src\a.rs"));
        check_frn_bijection(&usn, &store);

        // 2. Leaf Delete inside nested root subdir.
        assert!(usn.apply_events(&[UsnRecordEvent::Delete { frn: 101 }], &matcher, &mut store));
        assert!(!has_path(&store, r"D:\node_modules\tool\src\b.rs"));
        assert_eq!(store.file_count(), 2);
        check_frn_bijection(&usn, &store);

        // 3. Rename leaf from outside volume root into nested root subdir, then back out, then Delete.
        assert!(usn.apply_events(
            &[UsnRecordEvent::Rename {
                frn: 103,
                parent_frn: 12,
                name: "in_src.txt".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false
            }],
            &matcher,
            &mut store,
        ));
        assert!(has_path(&store, r"D:\node_modules\tool\src\in_src.txt"));
        assert!(usn.apply_events(
            &[UsnRecordEvent::Rename {
                frn: 103,
                parent_frn: 14,
                name: "back_out.txt".into(),
                is_dir: false,
                is_hidden: false,
                is_system: false
            }],
            &matcher,
            &mut store,
        ));
        assert!(!has_path(&store, r"D:\node_modules\tool\src\in_src.txt"));
        assert_eq!(store.file_count(), 2);

        // 4. Subdirectory subtree Rename: tests (contains t1.rs and a_moved.rs) -> specs under tool.
        assert!(usn.apply_events(
            &[UsnRecordEvent::Rename {
                frn: 13,
                parent_frn: 11,
                name: "specs".into(),
                is_dir: true,
                is_hidden: false,
                is_system: false
            }],
            &matcher,
            &mut store,
        ));
        assert!(
            has_path(&store, r"D:\node_modules\tool\specs\t1.rs"),
            "t1.rs lost in subtree rename: file_count={}",
            store.file_count()
        );
        assert!(
            has_path(&store, r"D:\node_modules\tool\specs\a_moved.rs"),
            "a_moved.rs lost in subtree rename"
        );
        assert!(!has_path(&store, r"D:\node_modules\tool\tests\t1.rs"));
        check_frn_bijection(&usn, &store);

        // 5. Subdirectory Delete: Delete specs dir FRN 13 -> child leaves and dir all removed.
        usn.apply_events(&[UsnRecordEvent::Delete { frn: 13 }], &matcher, &mut store);
        assert!(!has_path(&store, r"D:\node_modules\tool\specs\t1.rs"));
        assert!(!has_path(&store, r"D:\node_modules\tool\specs\a_moved.rs"));
        assert_eq!(store.file_count(), 0);
        check_frn_bijection(&usn, &store);
    }
}
