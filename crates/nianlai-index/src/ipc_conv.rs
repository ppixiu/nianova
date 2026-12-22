//! Pure bidirectional conversions between `nianlai-index` domain types and `nianlai-ipc` DTOs.

use std::path::PathBuf;

use nianlai_ipc::{
    CategoryCountsDto, ExclusionConfigDto, ExclusionRuleDto, ExclusionRuleKindDto, IndexModeDto,
    RuleDiffDto,
};

use crate::arena::{CategoryCounts, IndexMode};
use crate::exclusion::{ExclusionConfig, ExclusionRule, ExclusionRuleKind, RuleDiff};

/// Converts an [`IndexMode`] into its IPC DTO representation.
pub fn index_mode_to_dto(mode: IndexMode) -> IndexModeDto {
    match mode {
        IndexMode::ServiceConnected => IndexModeDto::ServiceConnected,
        IndexMode::FallbackDirIndex => IndexModeDto::FallbackDirIndex,
        IndexMode::Paused => IndexModeDto::Paused,
    }
}

/// Converts an [`IndexModeDto`] back into [`IndexMode`].
pub fn index_mode_from_dto(dto: IndexModeDto) -> IndexMode {
    match dto {
        IndexModeDto::ServiceConnected => IndexMode::ServiceConnected,
        IndexModeDto::FallbackDirIndex => IndexMode::FallbackDirIndex,
        IndexModeDto::Paused => IndexMode::Paused,
    }
}

/// Converts [`CategoryCounts`] into its IPC DTO representation.
pub fn category_counts_to_dto(counts: CategoryCounts) -> CategoryCountsDto {
    CategoryCountsDto {
        all: counts.all,
        app: counts.app,
        document: counts.document,
        image: counts.image,
        video: counts.video,
        audio: counts.audio,
        code: counts.code,
        archive: counts.archive,
        folder: counts.folder,
        other: counts.other,
    }
}

/// Converts a [`CategoryCountsDto`] back into [`CategoryCounts`].
pub fn category_counts_from_dto(dto: CategoryCountsDto) -> CategoryCounts {
    CategoryCounts {
        all: dto.all,
        app: dto.app,
        document: dto.document,
        image: dto.image,
        video: dto.video,
        audio: dto.audio,
        code: dto.code,
        archive: dto.archive,
        folder: dto.folder,
        other: dto.other,
    }
}

/// Converts an [`ExclusionRuleKind`] into its IPC DTO representation.
pub fn exclusion_rule_kind_to_dto(kind: ExclusionRuleKind) -> ExclusionRuleKindDto {
    match kind {
        ExclusionRuleKind::Directory => ExclusionRuleKindDto::Directory,
        ExclusionRuleKind::GlobPattern => ExclusionRuleKindDto::GlobPattern,
        ExclusionRuleKind::Extension => ExclusionRuleKindDto::Extension,
    }
}

/// Converts an [`ExclusionRuleKindDto`] back into [`ExclusionRuleKind`].
pub fn exclusion_rule_kind_from_dto(dto: ExclusionRuleKindDto) -> ExclusionRuleKind {
    match dto {
        ExclusionRuleKindDto::Directory => ExclusionRuleKind::Directory,
        ExclusionRuleKindDto::GlobPattern => ExclusionRuleKind::GlobPattern,
        ExclusionRuleKindDto::Extension => ExclusionRuleKind::Extension,
    }
}

/// Converts an [`ExclusionRule`] reference into its IPC DTO representation.
pub fn exclusion_rule_to_dto(rule: &ExclusionRule) -> ExclusionRuleDto {
    ExclusionRuleDto {
        id: rule.id.clone(),
        kind: exclusion_rule_kind_to_dto(rule.kind),
        pattern: rule.pattern.clone(),
        enabled: rule.enabled,
        source_pack: rule.source_pack.clone(),
    }
}

/// Converts an [`ExclusionRuleDto`] back into [`ExclusionRule`].
pub fn exclusion_rule_from_dto(dto: ExclusionRuleDto) -> ExclusionRule {
    ExclusionRule {
        id: dto.id,
        kind: exclusion_rule_kind_from_dto(dto.kind),
        pattern: dto.pattern,
        enabled: dto.enabled,
        source_pack: dto.source_pack,
    }
}

/// Converts an [`ExclusionConfig`] reference into its IPC DTO representation.
pub fn exclusion_config_to_dto(config: &ExclusionConfig) -> ExclusionConfigDto {
    ExclusionConfigDto {
        rules: config.rules.iter().map(exclusion_rule_to_dto).collect(),
        exclude_hidden: config.exclude_hidden,
        exclude_system: config.exclude_system,
        max_file_size_bytes: config.max_file_size_bytes,
    }
}

/// Converts an [`ExclusionConfigDto`] back into [`ExclusionConfig`].
pub fn exclusion_config_from_dto(dto: ExclusionConfigDto) -> ExclusionConfig {
    ExclusionConfig {
        rules: dto.rules.into_iter().map(exclusion_rule_from_dto).collect(),
        exclude_hidden: dto.exclude_hidden,
        exclude_system: dto.exclude_system,
        max_file_size_bytes: dto.max_file_size_bytes,
    }
}

/// Converts a [`RuleDiff`] reference into its IPC DTO representation.
pub fn rule_diff_to_dto(diff: &RuleDiff) -> RuleDiffDto {
    RuleDiffDto {
        has_additions: diff.has_additions,
        has_removals: diff.has_removals,
        needs_full_rescan: diff.needs_full_rescan,
        removed_dirs: diff
            .removed_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        newly_excluded_count: diff.newly_excluded_count,
    }
}

/// Converts a [`RuleDiffDto`] back into [`RuleDiff`].
pub fn rule_diff_from_dto(dto: RuleDiffDto) -> RuleDiff {
    RuleDiff {
        has_additions: dto.has_additions,
        has_removals: dto.has_removals,
        needs_full_rescan: dto.needs_full_rescan,
        removed_dirs: dto.removed_dirs.into_iter().map(PathBuf::from).collect(),
        newly_excluded_count: dto.newly_excluded_count,
    }
}

impl From<IndexMode> for IndexModeDto {
    fn from(value: IndexMode) -> Self {
        index_mode_to_dto(value)
    }
}

impl From<IndexModeDto> for IndexMode {
    fn from(value: IndexModeDto) -> Self {
        index_mode_from_dto(value)
    }
}

impl From<CategoryCounts> for CategoryCountsDto {
    fn from(value: CategoryCounts) -> Self {
        category_counts_to_dto(value)
    }
}

impl From<CategoryCountsDto> for CategoryCounts {
    fn from(value: CategoryCountsDto) -> Self {
        category_counts_from_dto(value)
    }
}

impl From<ExclusionRuleKind> for ExclusionRuleKindDto {
    fn from(value: ExclusionRuleKind) -> Self {
        exclusion_rule_kind_to_dto(value)
    }
}

impl From<ExclusionRuleKindDto> for ExclusionRuleKind {
    fn from(value: ExclusionRuleKindDto) -> Self {
        exclusion_rule_kind_from_dto(value)
    }
}

impl From<ExclusionRule> for ExclusionRuleDto {
    fn from(value: ExclusionRule) -> Self {
        exclusion_rule_to_dto(&value)
    }
}

impl From<ExclusionRuleDto> for ExclusionRule {
    fn from(value: ExclusionRuleDto) -> Self {
        exclusion_rule_from_dto(value)
    }
}

impl From<ExclusionConfig> for ExclusionConfigDto {
    fn from(value: ExclusionConfig) -> Self {
        exclusion_config_to_dto(&value)
    }
}

impl From<ExclusionConfigDto> for ExclusionConfig {
    fn from(value: ExclusionConfigDto) -> Self {
        exclusion_config_from_dto(value)
    }
}

impl From<RuleDiff> for RuleDiffDto {
    fn from(value: RuleDiff) -> Self {
        rule_diff_to_dto(&value)
    }
}

impl From<RuleDiffDto> for RuleDiff {
    fn from(value: RuleDiffDto) -> Self {
        rule_diff_from_dto(value)
    }
}
pub fn bound_root_to_dto(root: &crate::BoundRoot) -> nianlai_ipc::BoundRootDto {
    nianlai_ipc::BoundRootDto {
        resolved_path: None,
        configured_path: root.configured_path.to_string_lossy().into_owned(),
        relative_path: root.relative_path.to_string_lossy().into_owned(),
        volume: root
            .volume
            .as_ref()
            .map(|volume| nianlai_ipc::VolumeIdentityDto {
                guid: volume.guid.clone(),
                serial: volume.serial,
            }),
    }
}
