use super::*;

#[test]
fn ipc_conv_round_trips_all_types() {
    for mode in [
        IndexMode::ServiceConnected,
        IndexMode::FallbackDirIndex,
        IndexMode::Paused,
    ] {
        let dto = index_mode_to_dto(mode);
        assert_eq!(index_mode_from_dto(dto), mode);
        let dto_via_into: nianlai_ipc::IndexModeDto = mode.into();
        assert_eq!(dto_via_into, dto);
        assert_eq!(IndexMode::from(dto_via_into), mode);
    }

    let counts = CategoryCounts {
        all: 42,
        app: 3,
        document: 10,
        image: 5,
        video: 2,
        audio: 4,
        code: 8,
        archive: 1,
        folder: 6,
        other: 3,
    };
    let counts_dto = category_counts_to_dto(counts);
    assert_eq!(category_counts_from_dto(counts_dto.clone()), counts);
    assert_eq!(
        CategoryCounts::from(nianlai_ipc::CategoryCountsDto::from(counts)),
        counts
    );
    assert_eq!(counts_dto.code, 8);

    for kind in [
        ExclusionRuleKind::Directory,
        ExclusionRuleKind::GlobPattern,
        ExclusionRuleKind::Extension,
    ] {
        let dto = exclusion_rule_kind_to_dto(kind);
        assert_eq!(exclusion_rule_kind_from_dto(dto), kind);
        assert_eq!(
            ExclusionRuleKind::from(nianlai_ipc::ExclusionRuleKindDto::from(kind)),
            kind
        );
    }

    let rules = vec![
        ExclusionRule {
            id: "r1".into(),
            kind: ExclusionRuleKind::Directory,
            pattern: r"D:\Secret".into(),
            enabled: true,
            source_pack: None,
        },
        ExclusionRule {
            id: "r2".into(),
            kind: ExclusionRuleKind::GlobPattern,
            pattern: "node_modules".into(),
            enabled: true,
            source_pack: Some("开发目录".into()),
        },
        ExclusionRule {
            id: "r3".into(),
            kind: ExclusionRuleKind::Extension,
            pattern: ".iso".into(),
            enabled: false,
            source_pack: None,
        },
    ];
    for r in &rules {
        let r_dto = exclusion_rule_to_dto(r);
        assert_eq!(&exclusion_rule_from_dto(r_dto), r);
        assert_eq!(
            &ExclusionRule::from(nianlai_ipc::ExclusionRuleDto::from(r.clone())),
            r
        );
    }

    let cfg = ExclusionConfig {
        rules,
        exclude_hidden: true,
        exclude_system: false,
        max_file_size_bytes: Some(1024 * 1024),
    };
    let cfg_dto = exclusion_config_to_dto(&cfg);
    assert_eq!(exclusion_config_from_dto(cfg_dto), cfg);
    assert_eq!(
        ExclusionConfig::from(nianlai_ipc::ExclusionConfigDto::from(cfg.clone())),
        cfg
    );

    let diff = RuleDiff {
        newly_excluded_count: 17,
        removed_dirs: vec![PathBuf::from(r"D:\Old"), PathBuf::from(r"E:\Cache")],
        needs_full_rescan: true,
        has_additions: true,
        has_removals: true,
    };
    let diff_dto = rule_diff_to_dto(&diff);
    assert_eq!(rule_diff_from_dto(diff_dto), diff);
    assert_eq!(
        RuleDiff::from(nianlai_ipc::RuleDiffDto::from(diff.clone())),
        diff
    );
}
