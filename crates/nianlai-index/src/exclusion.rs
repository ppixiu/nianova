//! Compiled file/directory exclusion rules, preset packs, and incremental diffing.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use nianlai_ext_sdk::{FileEntry, NianlaiError, Result};
use serde::{Deserialize, Serialize};

/// Category of an exclusion rule entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExclusionRuleKind {
    /// Directory prefix match; skips the directory and its entire subtree.
    Directory,
    /// Glob pattern matched against entry names, path components, and (when containing `/`) paths.
    GlobPattern,
    /// Case-insensitive file extension match (leading dot optional).
    Extension,
}

/// Single user-editable or preset exclusion rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionRule {
    pub id: String,
    pub kind: ExclusionRuleKind,
    pub pattern: String,
    pub enabled: bool,
    pub source_pack: Option<String>,
}

/// Full exclusion configuration shared between scanning, watching, and pruning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionConfig {
    pub rules: Vec<ExclusionRule>,
    pub exclude_hidden: bool,
    pub exclude_system: bool,
    pub max_file_size_bytes: Option<u64>,
}

impl Default for ExclusionConfig {
    fn default() -> Self {
        Self {
            rules: preset_rule_packs(),
            exclude_hidden: false,
            exclude_system: true,
            max_file_size_bytes: None,
        }
    }
}

/// Incremental impact computed when transitioning from one [`ExclusionConfig`] to another.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuleDiff {
    /// Number of indexed entries removed by in-memory pruning (populated by the index engine).
    pub newly_excluded_count: usize,
    /// Directory rules removed or disabled; eligible for targeted rescan without full rebuild.
    pub removed_dirs: Vec<PathBuf>,
    /// True when glob/extension rules were removed or hidden/system/max-size constraints relaxed.
    pub needs_full_rescan: bool,
    /// True when new restrictions were added and an in-memory prune should run.
    pub has_additions: bool,
    /// True when any rule or constraint was removed or relaxed.
    pub has_removals: bool,
}

/// Returns the three built-in preset exclusion packs expanded into individual rules.
pub fn preset_rule_packs() -> Vec<ExclusionRule> {
    let packs: &[(&str, &str, &[&str])] = &[
        (
            "dev",
            "开发目录",
            &[
                "node_modules",
                ".git",
                "target",
                "dist",
                "build",
                "__pycache__",
            ],
        ),
        ("temp", "临时文件", &["*.tmp", "*.temp", "*.swp", "~$*"]),
        (
            "sys",
            "系统与缓存",
            &[
                "$RECYCLE.BIN",
                "System Volume Information",
                "*.cache",
                "Thumbs.db",
            ],
        ),
    ];

    let mut rules = Vec::new();
    for (slug, pack_name, patterns) in packs {
        for pattern in *patterns {
            let id_key: String = pattern
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            rules.push(ExclusionRule {
                id: format!("preset.{slug}.{id_key}"),
                kind: ExclusionRuleKind::GlobPattern,
                pattern: (*pattern).to_owned(),
                enabled: true,
                source_pack: Some((*pack_name).to_owned()),
            });
        }
    }
    rules
}

impl ExclusionConfig {
    /// Computes the incremental difference needed to transition from `self` to `next`.
    pub fn diff(&self, next: &ExclusionConfig) -> RuleDiff {
        let mut diff = RuleDiff::default();

        let (old_dirs, old_globs, old_exts) = active_rule_sets(self);
        let (new_dirs, new_globs, new_exts) = active_rule_sets(next);

        if new_dirs.keys().any(|k| !old_dirs.contains_key(k))
            || new_globs.iter().any(|k| !old_globs.contains(k))
            || new_exts.iter().any(|k| !old_exts.contains(k))
            || (!self.exclude_hidden && next.exclude_hidden)
            || (!self.exclude_system && next.exclude_system)
            || size_limit_tightened(self.max_file_size_bytes, next.max_file_size_bytes)
        {
            diff.has_additions = true;
        }

        for (norm_key, original) in &old_dirs {
            if !new_dirs.contains_key(norm_key) {
                diff.removed_dirs.push(PathBuf::from(original));
                diff.has_removals = true;
            }
        }

        let globs_removed = old_globs.iter().any(|k| !new_globs.contains(k));
        let exts_removed = old_exts.iter().any(|k| !new_exts.contains(k));
        let hidden_relaxed = self.exclude_hidden && !next.exclude_hidden;
        let system_relaxed = self.exclude_system && !next.exclude_system;
        let size_relaxed = size_limit_relaxed(self.max_file_size_bytes, next.max_file_size_bytes);

        if globs_removed || exts_removed || hidden_relaxed || system_relaxed || size_relaxed {
            diff.needs_full_rescan = true;
            diff.has_removals = true;
        }

        diff
    }
}

fn size_limit_tightened(old: Option<u64>, new: Option<u64>) -> bool {
    match (old, new) {
        (None, Some(_)) => true,
        (Some(o), Some(n)) => n < o,
        _ => false,
    }
}

fn size_limit_relaxed(old: Option<u64>, new: Option<u64>) -> bool {
    match (old, new) {
        (Some(_), None) => true,
        (Some(o), Some(n)) => n > o,
        _ => false,
    }
}

fn active_rule_sets(
    config: &ExclusionConfig,
) -> (
    std::collections::BTreeMap<String, String>,
    HashSet<String>,
    HashSet<String>,
) {
    let mut dirs = std::collections::BTreeMap::new();
    let mut globs = HashSet::new();
    let mut exts = HashSet::new();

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
                dirs.entry(norm).or_insert_with(|| trimmed.to_owned());
            }
            ExclusionRuleKind::GlobPattern => {
                globs.insert(normalize_glob_pattern(trimmed));
            }
            ExclusionRuleKind::Extension => {
                let ext = normalize_extension(trimmed);
                if !ext.is_empty() {
                    exts.insert(ext);
                }
            }
        }
    }

    (dirs, globs, exts)
}

/// Immutable compiled rule matcher safe to share across scanning, watching, and pruning threads.
pub struct ExclusionMatcher {
    dir_prefixes: Vec<String>,
    component_globs: GlobSet,
    path_globs: GlobSet,
    has_component_globs: bool,
    has_path_globs: bool,
    extensions: HashSet<String>,
    exclude_hidden: bool,
    exclude_system: bool,
    max_file_size_bytes: Option<u64>,
}

impl std::fmt::Debug for ExclusionMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExclusionMatcher")
            .field("dir_prefixes", &self.dir_prefixes.len())
            .field("has_component_globs", &self.has_component_globs)
            .field("has_path_globs", &self.has_path_globs)
            .field("extensions", &self.extensions.len())
            .field("exclude_hidden", &self.exclude_hidden)
            .field("exclude_system", &self.exclude_system)
            .field("max_file_size_bytes", &self.max_file_size_bytes)
            .finish()
    }
}

impl ExclusionMatcher {
    /// Compiles an [`ExclusionConfig`] into an immutable matcher.
    ///
    /// Returns [`NianlaiError::InvalidInput`] if any enabled glob pattern fails to compile.
    pub fn compile(config: &ExclusionConfig) -> Result<Self> {
        let mut dir_prefixes = Vec::new();
        let mut component_builder = GlobSetBuilder::new();
        let mut path_builder = GlobSetBuilder::new();
        let mut has_component_globs = false;
        let mut has_path_globs = false;
        let mut extensions = HashSet::new();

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
                        dir_prefixes.push(norm);
                    }
                }
                ExclusionRuleKind::GlobPattern => {
                    let norm = normalize_glob_pattern(trimmed);
                    if norm.contains('/') {
                        let norm_trimmed = norm.trim_end_matches('/');
                        if norm_trimmed.is_empty() {
                            continue;
                        }
                        let pat = if norm_trimmed.starts_with("**/") {
                            norm_trimmed.to_owned()
                        } else {
                            format!("**/{}", norm_trimmed.trim_start_matches('/'))
                        };
                        let glob = GlobBuilder::new(&pat)
                            .case_insensitive(true)
                            .literal_separator(false)
                            .build()
                            .map_err(|e| {
                                NianlaiError::InvalidInput(format!(
                                    "invalid glob pattern {:?}: {e}",
                                    rule.pattern
                                ))
                            })?;
                        path_builder.add(glob);
                        if !pat.ends_with("/**") {
                            let desc_pat = format!("{pat}/**");
                            let desc_glob = GlobBuilder::new(&desc_pat)
                                .case_insensitive(true)
                                .literal_separator(false)
                                .build()
                                .map_err(|e| {
                                    NianlaiError::InvalidInput(format!(
                                        "invalid glob pattern {:?}: {e}",
                                        rule.pattern
                                    ))
                                })?;
                            path_builder.add(desc_glob);
                        }
                        has_path_globs = true;
                    } else {
                        let glob = GlobBuilder::new(&norm)
                            .case_insensitive(true)
                            .literal_separator(false)
                            .build()
                            .map_err(|e| {
                                NianlaiError::InvalidInput(format!(
                                    "invalid glob pattern {:?}: {e}",
                                    rule.pattern
                                ))
                            })?;
                        component_builder.add(glob);
                        has_component_globs = true;
                    }
                }
                ExclusionRuleKind::Extension => {
                    let ext = normalize_extension(trimmed);
                    if !ext.is_empty() {
                        extensions.insert(ext);
                    }
                }
            }
        }

        let component_globs = component_builder
            .build()
            .map_err(|e| NianlaiError::InvalidInput(format!("failed to build glob set: {e}")))?;
        let path_globs = path_builder
            .build()
            .map_err(|e| NianlaiError::InvalidInput(format!("failed to build path glob set: {e}")))?;

        Ok(Self {
            dir_prefixes,
            component_globs,
            path_globs,
            has_component_globs,
            has_path_globs,
            extensions,
            exclude_hidden: config.exclude_hidden,
            exclude_system: config.exclude_system,
            max_file_size_bytes: config.max_file_size_bytes,
        })
    }

    /// Returns `true` if a directory and its entire subtree should be skipped.
    pub fn should_exclude_dir(
        &self,
        path: &Path,
        name: &str,
        is_hidden: bool,
        is_system: bool,
    ) -> bool {
        if (self.exclude_hidden && is_hidden) || (self.exclude_system && is_system) {
            return true;
        }
        if self.has_component_globs && self.component_globs.is_match(name) {
            return true;
        }
        if !self.dir_prefixes.is_empty() || self.has_path_globs {
            let norm = normalize_path_for_match(path);
            if self.matches_dir_prefix(&norm) {
                return true;
            }
            if self.has_path_globs && self.path_globs.is_match(&norm) {
                return true;
            }
        }
        self.has_component_globs && self.any_ancestor_matches_glob(path)
    }

    /// Returns `true` if an explicitly configured root directory should be skipped.
    ///
    /// Ignores `exclude_hidden` and `exclude_system` because NTFS volume roots (e.g. `D:\`)
    /// commonly carry `HIDDEN | SYSTEM`, while still honoring explicit directory/glob rules.
    pub fn should_exclude_root_dir(&self, path: &Path, name: &str) -> bool {
        self.should_exclude_dir(path, name, false, false)
    }

    /// Returns `true` if a file entry should be excluded.
    pub fn should_exclude_file(
        &self,
        path: &Path,
        name: &str,
        ext: &str,
        size_bytes: u64,
        is_hidden: bool,
        is_system: bool,
    ) -> bool {
        if (self.exclude_hidden && is_hidden) || (self.exclude_system && is_system) {
            return true;
        }
        if let Some(limit) = self.max_file_size_bytes
            && size_bytes > limit
        {
            return true;
        }
        if !self.extensions.is_empty() {
            let norm_ext = normalize_extension(ext);
            if !norm_ext.is_empty() && self.extensions.contains(&norm_ext) {
                return true;
            }
        }
        if self.has_component_globs && self.component_globs.is_match(name) {
            return true;
        }
        if !self.dir_prefixes.is_empty() || self.has_path_globs {
            let norm = normalize_path_for_match(path);
            if self.matches_dir_prefix(&norm) {
                return true;
            }
            if self.has_path_globs && self.path_globs.is_match(&norm) {
                return true;
            }
        }
        self.has_component_globs && self.any_ancestor_matches_glob(path)
    }

    /// Returns `true` if `entry` should be excluded.
    pub fn should_exclude_entry(&self, entry: &FileEntry) -> bool {
        let path = Path::new(&entry.path);
        if entry.is_dir {
            self.should_exclude_dir(path, &entry.name, entry.is_hidden, entry.is_system)
        } else {
            self.should_exclude_file(
                path,
                &entry.name,
                &entry.extension,
                entry.size_bytes,
                entry.is_hidden,
                entry.is_system,
            )
        }
    }

    /// Fast-path file check when the caller has already verified the parent directory is allowed.
    pub(crate) fn should_exclude_leaf_file(
        &self,
        full_path: &Path,
        name: &str,
        ext: &str,
        size_bytes: u64,
        is_hidden: bool,
        is_system: bool,
    ) -> bool {
        if (self.exclude_hidden && is_hidden) || (self.exclude_system && is_system) {
            return true;
        }
        if let Some(limit) = self.max_file_size_bytes
            && size_bytes > limit
        {
            return true;
        }
        if !self.extensions.is_empty() {
            let norm_ext = normalize_extension(ext);
            if !norm_ext.is_empty() && self.extensions.contains(&norm_ext) {
                return true;
            }
        }
        if self.has_component_globs && self.component_globs.is_match(name) {
            return true;
        }
        if !self.dir_prefixes.is_empty() || self.has_path_globs {
            let norm = normalize_path_for_match(full_path);
            if self.matches_dir_prefix(&norm) {
                return true;
            }
            if self.has_path_globs && self.path_globs.is_match(&norm) {
                return true;
            }
        }
        false
    }

    fn matches_dir_prefix(&self, normalized_path: &str) -> bool {
        self.dir_prefixes.iter().any(|prefix| {
            if normalized_path == prefix {
                return true;
            }
            if let Some(rest) = normalized_path.strip_prefix(prefix.as_str()) {
                return prefix.ends_with('/') || rest.starts_with('/');
            }
            false
        })
    }

    fn any_ancestor_matches_glob(&self, path: &Path) -> bool {
        for component in path.components() {
            if let Component::Normal(seg) = component {
                let s = seg.to_string_lossy();
                if self.component_globs.is_match(s.as_ref()) {
                    return true;
                }
            }
        }
        false
    }
}

pub(crate) fn normalize_path_for_match(path: &Path) -> String {
    normalize_dir_key(&path.to_string_lossy())
}

pub(crate) fn normalize_dir_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let replaced = trimmed.replace('\\', "/");
    let has_unc_prefix = replaced.starts_with("//");

    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_slash = false;
    for (idx, ch) in replaced.char_indices() {
        if ch == '/' {
            if (idx < 2 && has_unc_prefix) || !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }

    // Preserve root slashes like "/" or "C:/".
    let is_drive_root = collapsed.len() == 3
        && collapsed.as_bytes()[1] == b':'
        && collapsed.as_bytes()[2] == b'/';
    if collapsed.len() > 1 && !is_drive_root {
        while collapsed.ends_with('/') {
            collapsed.pop();
        }
    }

    #[cfg(windows)]
    {
        collapsed.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        collapsed
    }
}

fn normalize_glob_pattern(raw: &str) -> String {
    raw.trim().replace('\\', "/").to_lowercase()
}

fn normalize_extension(raw: &str) -> String {
    raw.trim().trim_start_matches('.').to_ascii_lowercase()
}
