//! Compiled file/directory exclusion rules, preset packs, and incremental diffing.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use nianova_ext_sdk::{FileEntry, NianovaError, Result};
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
                "Windows",
                "ProgramData",
                "WinSxS",
                "Recovery",
                "MSOCache",
                "AppData/Local/Temp",
                "AppData/Local/Packages",
                "AppData/Local/Microsoft/Windows",
                "AppData/LocalLow",
                "AppData/Local/CrashDumps",
                "AppData/Local/D3DSCache",
                "AppData/Local/Google/Chrome/User Data",
                "AppData/Local/Microsoft/Edge/User Data",
                "AppData/Local/NVIDIA",
            ],
        ),
        // Versioned IDs let migration add these rules without restoring deleted legacy rules.
        (
            "sys.v3",
            "系统与缓存",
            &[
                "AppData/Local/Microsoft/EdgeWebView",
                "AppData/Local/JetBrains",
                "AppData/Local/pip",
                "AppData/Local/npm-cache",
                "AppData/Local/AMD",
                "AppData/Local/Intel",
                "AppData/Roaming/Code/Cache",
                "AppData/Roaming/Code/CachedData",
                "AppData/Roaming/Code/logs",
                "PerfLogs",
                "$Extend",
                "*.wal",
                "*.shm",
                "*.etl",
                "*.pf",
                "*.dmp",
                "*.ldb",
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
                enabled: !matches!(*pattern, "target" | "build" | "dist"),
                source_pack: Some((*pack_name).to_owned()),
            });
        }
    }
    rules
}

impl ExclusionConfig {
    /// Explain a blocked root on a settings change, never on the scan hot path.
    pub fn blocking_root_rule(&self, root: &Path) -> Result<Option<&ExclusionRule>> {
        let name = root.file_name().unwrap_or_default().to_string_lossy();
        for rule in self.rules.iter().filter(|r| r.enabled) {
            let config = Self {
                rules: vec![rule.clone()],
                exclude_hidden: false,
                exclude_system: false,
                max_file_size_bytes: None,
            };
            if ExclusionMatcher::compile(&config)?.should_exclude_root_dir(root, &name) {
                return Ok(Some(rule));
            }
        }
        Ok(None)
    }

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

    (dirs, globs, exts)
}

// Keep the wire format stable. Preset IDs survive persistence and IPC, whereas
// the localized pack label is display-only. User globs retain their own scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GlobScope {
    DeveloperDirectory,
    ProtectedDirectory,
    ChildOnlyDirectory,
    File,
    Directory,
    Any,
}

impl ExclusionRule {
    fn glob_scope(&self) -> GlobScope {
        if self.source_pack.is_some() {
            if self.id.starts_with("preset.dev.") {
                return GlobScope::DeveloperDirectory;
            }
            if self.id.starts_with("preset.sys.") {
                if matches!(
                    self.pattern.as_str(),
                    "$RECYCLE.BIN"
                        | "System Volume Information"
                        | "Windows"
                        | "ProgramData"
                        | "WinSxS"
                        | "Recovery"
                        | "MSOCache"
                        | "PerfLogs"
                        | "$Extend"
                ) {
                    return GlobScope::ProtectedDirectory;
                }
                if matches!(
                    self.pattern.as_str(),
                    "AppData/Local/Temp"
                        | "AppData/Local/Packages"
                        | "AppData/Local/Microsoft/Windows"
                        | "AppData/LocalLow"
                        | "AppData/Local/CrashDumps"
                        | "AppData/Local/D3DSCache"
                        | "AppData/Local/Google/Chrome/User Data"
                        | "AppData/Local/Microsoft/Edge/User Data"
                        | "AppData/Local/NVIDIA"
                        | "AppData/Local/Microsoft/EdgeWebView"
                        | "AppData/Local/JetBrains"
                        | "AppData/Local/pip"
                        | "AppData/Local/npm-cache"
                        | "AppData/Local/AMD"
                        | "AppData/Local/Intel"
                        | "AppData/Roaming/Code/Cache"
                        | "AppData/Roaming/Code/CachedData"
                        | "AppData/Roaming/Code/logs"
                ) {
                    return GlobScope::ChildOnlyDirectory;
                }
            }
            if self.id.starts_with("preset.temp.") || self.id.starts_with("preset.sys.") {
                return GlobScope::File;
            }
        }
        if self.pattern.trim().ends_with(['/', '\\']) {
            GlobScope::Directory
        } else {
            GlobScope::Any
        }
    }

    // Older UI versions wrote custom.<timestamp>.<sequence>. Preserve their
    // cross-directory wildcards when reading an existing settings database.
    fn legacy_separators(&self) -> bool {
        self.id
            .strip_prefix("custom.")
            .and_then(|id| id.split_once('.'))
            .is_some_and(|(timestamp, _)| timestamp.parse::<u64>().is_ok())
    }
}

pub(crate) fn glob_rule_key(rule: &ExclusionRule) -> String {
    format!(
        "{:?}:{}:{}",
        rule.glob_scope(),
        rule.legacy_separators(),
        normalize_glob_pattern(&rule.pattern)
    )
}

/// Immutable compiled rule matcher safe to share across scanning, watching, and pruning threads.
pub struct ExclusionMatcher {
    dir_prefixes: Vec<String>,
    developer_dirs: GlobSet,
    protected_dirs: GlobSet,
    child_only_paths: GlobSet,
    has_child_only_paths: bool,
    files_only: GlobSet,
    directories_only: GlobSet,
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
    /// Returns [`NianovaError::InvalidInput`] if any enabled glob pattern fails to compile.
    pub fn compile(config: &ExclusionConfig) -> Result<Self> {
        let mut dir_prefixes = Vec::new();
        let mut developer_dirs = GlobSetBuilder::new();
        let mut protected_dirs = GlobSetBuilder::new();
        let mut child_only_builder = GlobSetBuilder::new();
        let mut has_child_only_paths = false;
        let mut files_only = GlobSetBuilder::new();
        let mut directories_only = GlobSetBuilder::new();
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
                    let scope = rule.glob_scope();
                    let compile = |pattern: &str| {
                        GlobBuilder::new(pattern)
                            .case_insensitive(true)
                            .literal_separator(!rule.legacy_separators())
                            .build()
                            .map_err(|e| {
                                NianovaError::InvalidInput(format!(
                                    "invalid glob pattern {:?}: {e}",
                                    rule.pattern
                                ))
                            })
                    };
                    let path_pattern = norm.trim_end_matches('/');
                    if path_pattern.is_empty() {
                        continue;
                    }
                    if norm.contains('/') {
                        let pat = if path_pattern.starts_with("**/") {
                            path_pattern.to_owned()
                        } else {
                            format!("**/{}", path_pattern.trim_start_matches('/'))
                        };
                        if scope == GlobScope::ChildOnlyDirectory {
                            // Only prune when traversal meets this directory itself via
                            // `should_exclude_child_dir`; never block explicit roots or files.
                            child_only_builder.add(compile(&pat)?);
                            has_child_only_paths = true;
                            continue;
                        }
                        if scope == GlobScope::Directory {
                            directories_only.add(compile(&pat)?);
                        } else {
                            path_builder.add(compile(&pat)?);
                        }
                        if !pat.ends_with("/**") {
                            path_builder.add(compile(&format!("{pat}/**"))?);
                        }
                        has_path_globs = true;
                    } else {
                        let builder = match scope {
                            GlobScope::DeveloperDirectory => &mut developer_dirs,
                            GlobScope::ProtectedDirectory => &mut protected_dirs,
                            GlobScope::File => &mut files_only,
                            GlobScope::Any
                            | GlobScope::Directory
                            | GlobScope::ChildOnlyDirectory => {
                                has_component_globs = true;
                                &mut component_builder
                            }
                        };
                        builder.add(compile(&norm)?);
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

        let build = |builder: GlobSetBuilder| {
            builder
                .build()
                .map_err(|e| NianovaError::InvalidInput(format!("failed to build glob set: {e}")))
        };
        Ok(Self {
            dir_prefixes,
            developer_dirs: build(developer_dirs)?,
            protected_dirs: build(protected_dirs)?,
            child_only_paths: build(child_only_builder)?,
            has_child_only_paths,
            files_only: build(files_only)?,
            directories_only: build(directories_only)?,
            component_globs: build(component_builder)?,
            path_globs: build(path_builder)?,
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
        self.should_exclude_child_dir(path, name, is_hidden, is_system)
            || self.ancestor_excluded(path, true)
    }

    /// Fast check for a child whose parent was accepted during traversal.
    pub(crate) fn should_exclude_child_dir(
        &self,
        path: &Path,
        name: &str,
        is_hidden: bool,
        is_system: bool,
    ) -> bool {
        (self.exclude_hidden && is_hidden)
            || (self.exclude_system && is_system)
            || self.developer_dirs.is_match(name)
            || self.directory_rule_matches(path, name)
            || (self.has_child_only_paths
                && self
                    .child_only_paths
                    .is_match(normalize_path_for_match(path)))
    }

    fn directory_rule_matches(&self, path: &Path, name: &str) -> bool {
        self.protected_dirs.is_match(name)
            || self.component_globs.is_match(name)
            || self.path_rule_matches(path, true)
    }

    fn path_rule_matches(&self, path: &Path, directory: bool) -> bool {
        if self.dir_prefixes.is_empty() && !self.has_path_globs {
            return false;
        }
        let normalized = normalize_path_for_match(path);
        self.matches_dir_prefix(&normalized)
            || self.path_globs.is_match(&normalized)
            || (directory && self.directories_only.is_match(&normalized))
    }

    /// Explicit roots take precedence over developer presets. System protection
    /// and user exclusions always apply, even above the configured root.
    pub fn should_exclude_root_dir(&self, path: &Path, name: &str) -> bool {
        self.directory_rule_matches(path, name) || self.ancestor_excluded(path, false)
    }

    /// Checks watcher paths without reading attributes. Unknown entry types
    /// still honor rules that apply to both files and directories.
    pub(crate) fn should_exclude_path_fast(
        &self,
        path: &Path,
        is_dir: Option<bool>,
        root_keys: &[String],
    ) -> bool {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let key = normalize_path_for_match(path);
        if root_keys.contains(&key) {
            return self.should_exclude_root_dir(path, &name);
        }
        let excluded = match is_dir {
            Some(true) => self.should_exclude_child_dir(path, &name, false, false),
            Some(false) => {
                let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
                self.should_exclude_leaf_file(path, &name, ext, 0, false, false)
            }
            None => {
                self.component_globs.is_match(name.as_ref()) || self.path_rule_matches(path, false)
            }
        };
        if excluded {
            return true;
        }

        for parent in path.ancestors().skip(1) {
            let name = parent
                .file_name()
                .unwrap_or(parent.as_os_str())
                .to_string_lossy();
            if root_keys.contains(&normalize_path_for_match(parent)) {
                return self.should_exclude_root_dir(parent, &name);
            }
            if self.should_exclude_child_dir(parent, &name, false, false) {
                return true;
            }
        }
        false
    }

    /// Returns true if a file or an ancestor matches an exclusion.
    pub fn should_exclude_file(
        &self,
        path: &Path,
        name: &str,
        ext: &str,
        size_bytes: u64,
        is_hidden: bool,
        is_system: bool,
    ) -> bool {
        self.should_exclude_leaf_file(path, name, ext, size_bytes, is_hidden, is_system)
            || self.ancestor_excluded(path, true)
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
        self.files_only.is_match(name)
            || self.component_globs.is_match(name)
            || self.path_rule_matches(full_path, false)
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

    fn ancestor_excluded(&self, path: &Path, include_developer: bool) -> bool {
        if !self.has_component_globs
            && self.protected_dirs.is_empty()
            && (!include_developer || self.developer_dirs.is_empty())
        {
            return false;
        }
        path.parent().is_some_and(|parent| {
            parent.components().any(|component| {
                let Component::Normal(seg) = component else {
                    return false;
                };
                let name = seg.to_string_lossy();
                self.component_globs.is_match(name.as_ref())
                    || self.protected_dirs.is_match(name.as_ref())
                    || (include_developer && self.developer_dirs.is_match(name.as_ref()))
            })
        })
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

    let trimmed = trimmed
        .strip_prefix(r"\\?\")
        .filter(|s| s.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(trimmed);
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
    let is_drive_root =
        collapsed.len() == 3 && collapsed.as_bytes()[1] == b':' && collapsed.as_bytes()[2] == b'/';
    if collapsed.len() > 1 && !is_drive_root {
        while collapsed.ends_with('/') {
            collapsed.pop();
        }
    }

    collapsed.to_lowercase()
}

fn normalize_glob_pattern(raw: &str) -> String {
    raw.trim().replace('\\', "/").to_lowercase()
}

pub(crate) fn normalize_extension(raw: &str) -> String {
    raw.trim()
        .strip_prefix("*.")
        .unwrap_or(raw.trim())
        .trim_start_matches('.')
        .to_ascii_lowercase()
}
