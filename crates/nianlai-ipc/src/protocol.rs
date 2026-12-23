//! Strictly read-only IPC protocol DTOs for `nianlai-indexd`.

use nianlai_ext_sdk::{FileCategory, SearchResultItem};
use serde::{Deserialize, Serialize};

/// Default platform pipe identifier for the Nianlai index daemon.
pub const DEFAULT_PIPE_NAME: &str = "nookloom.nianlai.indexd.v5";

/// High-level operating mode reported by the index subsystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexModeDto {
    ServiceConnected,
    FallbackDirIndex,
    Paused,
}

/// Per-volume indexing backend status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeBackendStatusDto {
    UsnMft { volume: String },
    DirFallback { volume: String, reason: String },
}

/// Snapshot of index daemon status and volume coverage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStatusDto {
    pub mode: IndexModeDto,
    pub file_count: usize,
    pub dir_count: usize,
    pub last_updated_ts: i64,
    pub is_paused: bool,
    pub is_scanning: bool,
    pub volumes: Vec<VolumeBackendStatusDto>,
    pub service_version: String,
    pub offline_roots: usize,
    pub volume_epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeIdentityDto {
    pub guid: String,
    pub serial: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundRootDto {
    pub configured_path: String,
    pub resolved_path: Option<String>,
    pub volume: Option<VolumeIdentityDto>,
    pub relative_path: String,
}

/// Kind of path/file exclusion rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExclusionRuleKindDto {
    Directory,
    GlobPattern,
    Extension,
}

/// Serializable exclusion rule entry shared across IPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionRuleDto {
    pub id: String,
    pub kind: ExclusionRuleKindDto,
    pub pattern: String,
    pub enabled: bool,
    pub source_pack: Option<String>,
}

/// Complete exclusion configuration sent to the index service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionConfigDto {
    pub rules: Vec<ExclusionRuleDto>,
    pub exclude_hidden: bool,
    pub exclude_system: bool,
    pub max_file_size_bytes: Option<u64>,
}

/// Diff summary produced after applying updated exclusion rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleDiffDto {
    pub has_additions: bool,
    pub has_removals: bool,
    pub needs_full_rescan: bool,
    pub removed_dirs: Vec<String>,
    pub newly_excluded_count: usize,
}

/// Hit counts grouped by [`FileCategory`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryCountsDto {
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

/// Ranked search hit returned by the index service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHitDto {
    pub item: SearchResultItem,
    pub score: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDto {
    pub path: String,
    pub open_count: u64,
    pub last_opened_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchContextDto {
    pub now_ms: i64,
    pub usage: Vec<UsageDto>,
    pub app_paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseRevisionDto {
    pub session: u64,
    pub files: u64,
    pub apps: u64,
    pub config: u64,
    pub volumes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseCursorDto {
    pub revision: BrowseRevisionDto,
    pub category: FileCategory,
    pub last_modified_ts: i64,
    pub last_path_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendationDto {
    pub group: u8,
    pub item: SearchResultItem,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankedPageCursorDto {
    pub query: String,
    pub category: FileCategory,
    pub session_id: u64,
    pub revision: BrowseRevisionDto,
    pub last_score: i64,
    pub last_key: String,
}

/// Client-to-daemon IPC requests.
///
/// Per ADR-004, this protocol is strictly limited to indexing, status, and read-only querying;
/// destructive or process-launching commands are never exposed over IPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexRequest {
    Ping,
    GetStatus,
    SetRoots {
        roots: Vec<String>,
    },
    SetBoundRoots {
        roots: Vec<BoundRootDto>,
    },
    SetExclusions {
        config: ExclusionConfigDto,
    },
    SetPaused {
        paused: bool,
    },
    TriggerRescan,
    Query {
        request_id: u64,
        query: String,
        category: FileCategory,
        limit: usize,
        mru_boost: Vec<(String, i64)>,
    },
    RankedQuery {
        request_id: u64,
        query: String,
        category: FileCategory,
        limit: usize,
        context: SearchContextDto,
    },
    QuickRecommendations {
        category: FileCategory,
        context: SearchContextDto,
    },
    Browse {
        category: FileCategory,
        page_size: u16,
        cursor: Option<BrowseCursorDto>,
        app_paths: Vec<String>,
    },
    RankedPage {
        request_id: u64,
        session_id: u64,
        query: String,
        category: FileCategory,
        page_size: u16,
        cursor: Option<RankedPageCursorDto>,
        context: SearchContextDto,
    },
}

/// Daemon-to-client IPC responses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexResponse {
    Pong {
        protocol_version: u16,
        service_version: String,
    },
    Ack,
    Status(IndexStatusDto),
    ExclusionsApplied(RuleDiffDto),
    QueryResult {
        request_id: u64,
        hits: Vec<SearchHitDto>,
        counts: CategoryCountsDto,
    },
    Recommendations(Vec<RecommendationDto>),
    BrowsePage {
        items: Vec<SearchResultItem>,
        counts: CategoryCountsDto,
        next: Option<BrowseCursorDto>,
        revision: BrowseRevisionDto,
    },
    Error {
        code: String,
        message: String,
    },
    RankedPage {
        request_id: u64,
        hits: Vec<SearchHitDto>,
        counts: CategoryCountsDto,
        has_more: bool,
        revision: BrowseRevisionDto,
    },
}
