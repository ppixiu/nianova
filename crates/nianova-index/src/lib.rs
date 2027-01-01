//! Compact in-memory file index, exclusion matcher, and pinyin/fuzzy ranking engine.

pub mod arena;
pub mod browse;
pub mod client;
pub mod engine;
pub mod exclusion;
mod highlight;
pub mod ipc_conv;
mod launcher;
pub mod mapped_store;
pub use highlight::{literal_title_highlights, ranked_title_highlights};
pub mod query;
pub mod ranked_page;
pub mod ranking;
pub mod root_delta;
pub mod search;
pub mod snapshot;
pub mod usn_store;
pub mod volume_registry;

pub use arena::{
    CategoryCounts, DirNode, FLAG_HAS_CJK, FLAG_HIDDEN, FLAG_IS_DIR, FLAG_SYSTEM, FileNode,
    IndexMode, IndexStats, IndexStore, NO_PARENT, has_cjk,
};
pub use client::HybridIndexEngine;
pub use engine::{FallbackIndexEngine, SnapshotCallback, StatusCallback, sync_scan_into_store};
pub use exclusion::{
    ExclusionConfig, ExclusionMatcher, ExclusionRule, ExclusionRuleKind, RuleDiff,
    preset_rule_packs,
};
pub use ipc_conv::{
    category_counts_from_dto, category_counts_to_dto, exclusion_config_from_dto,
    exclusion_config_to_dto, exclusion_rule_from_dto, exclusion_rule_kind_from_dto,
    exclusion_rule_kind_to_dto, exclusion_rule_to_dto, index_mode_from_dto, index_mode_to_dto,
    rule_diff_from_dto, rule_diff_to_dto,
};
pub use launcher::LauncherApp;
pub use mapped_store::{
    DELTA_COMPACTION_THRESHOLD, DeltaOverlay, MAPPED_MAGIC, MAPPED_RECENT_WINDOW_SECS,
    MAPPED_VERSION, MappedDirNode, MappedFileNode, MappedIndexStore, StreamingV5Builder,
    V5_HEADER_LEN,
};
pub use nianova_ipc::{DEFAULT_PIPE_NAME, VolumeBackendStatusDto};
pub use query::{
    CompareOp, DateFilter, ParsedQuery, QueryBranch, QueryFilter, QueryTerm, SizeFilter, TypeFilter,
};
pub use root_delta::{RootChangeOutcome, RootDelta, ScanRegion, plan_root_change};
pub use search::SearchEngine;
pub use snapshot::{MAX_SNAPSHOT_BYTES, SnapshotLoadStatus, exclusion_config_hash};
pub use usn_store::UsnVolumeIndex;
pub use volume_registry::{BoundRoot, VolumeDelta, VolumeRegistry, relative_volume_path};

#[cfg(test)]
mod tests;
