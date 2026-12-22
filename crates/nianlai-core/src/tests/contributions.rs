use super::*;

#[test]
fn resolved_context_actions_pinning_grouping_and_all_advanced_listing() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(CoreExtension::new())).unwrap();
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_CONTEXT_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::AdvancedContextMenu),
    }))
    .unwrap();

    let mut zeta = make_manifest("official.zeta", ExtensionKind::OfficialExtension);
    zeta.display_name = "乙插件".into();
    mgr.register(Box::new(ActionListExtension {
        manifest: zeta,
        actions: vec![
            ContextActionContribution {
                id: "official.zeta.b".into(),
                command_id: "official.zeta.b".into(),
                label: "乙-B".into(),
                group: ActionGroup::Advanced,
                source_name: "乙".into(),
                predicate: FilePredicate::Any,
                order: 20,
            },
            ContextActionContribution {
                id: "official.zeta.img".into(),
                command_id: "official.zeta.img".into(),
                label: "乙-图片专用".into(),
                group: ActionGroup::Advanced,
                source_name: "乙".into(),
                predicate: FilePredicate::Categories(vec![FileCategory::Image]),
                order: 10,
            },
        ],
    }))
    .unwrap();

    let mut alpha = make_manifest("official.alpha", ExtensionKind::OfficialExtension);
    alpha.display_name = "甲插件".into();
    mgr.register(Box::new(ActionListExtension {
        manifest: alpha,
        actions: vec![
            ContextActionContribution {
                id: "official.alpha.two".into(),
                command_id: "official.alpha.two".into(),
                label: "A项".into(),
                group: ActionGroup::Advanced,
                source_name: "甲".into(),
                predicate: FilePredicate::Any,
                order: 20,
            },
            ContextActionContribution {
                id: "official.alpha.one".into(),
                command_id: "official.alpha.one".into(),
                label: "Z项".into(),
                group: ActionGroup::Advanced,
                source_name: "甲".into(),
                predicate: FilePredicate::Any,
                order: 10,
            },
        ],
    }))
    .unwrap();

    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
    mgr.set_context_menu_policy(ContextMenuPolicy {
        pinned_action_ids: vec!["official.zeta.b".into()],
        sort_mode: ContextActionSort::Order,
    });

    let txt = sample_text_entry();
    let (core, pinned, grouped) = mgr.resolved_context_actions_for(&txt);
    assert_eq!(core.len(), 5);
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].action.id, "official.zeta.b");
    assert!(pinned[0].pinned);
    assert_eq!(pinned[0].extension_name, "乙插件");
    let grouped_ids: Vec<_> = grouped.iter().map(|a| a.action.id.as_str()).collect();
    assert_eq!(
        grouped_ids,
        vec!["official.alpha.one", "official.alpha.two"]
    );

    // Switch intra-plugin sort to Label.
    mgr.set_context_menu_policy(ContextMenuPolicy {
        pinned_action_ids: vec!["official.zeta.b".into()],
        sort_mode: ContextActionSort::Label,
    });
    let (_, _, grouped_label) = mgr.resolved_context_actions_for(&txt);
    let grouped_label_ids: Vec<_> = grouped_label.iter().map(|a| a.action.id.as_str()).collect();
    assert_eq!(
        grouped_label_ids,
        vec!["official.alpha.two", "official.alpha.one"]
    );

    // all_registered_advanced_actions includes predicate-filtered actions regardless of gate state.
    mgr.set_enabled(TEST_CONTEXT_GATE_ID, false).unwrap();
    let (core2, pinned2, grouped2) = mgr.resolved_context_actions_for(&txt);
    assert_eq!(core2.len(), 5);
    assert!(pinned2.is_empty());
    assert!(grouped2.is_empty());

    let all_adv = mgr.all_registered_advanced_actions();
    assert_eq!(all_adv.len(), 4);
    assert!(all_adv.iter().any(|a| a.action.id == "official.zeta.img"));
    assert!(
        all_adv
            .iter()
            .find(|a| a.action.id == "official.zeta.b")
            .unwrap()
            .pinned
    );
}

#[test]
fn preview_winner_selection_routes_specificity_priority_id_and_custom_pool() {
    struct SpecPreviewProvider {
        id: &'static str,
        priority: i32,
        spec: u8,
        exts: &'static [&'static str],
    }
    impl PreviewProvider for SpecPreviewProvider {
        fn id(&self) -> &str {
            self.id
        }
        fn priority(&self) -> i32 {
            self.priority
        }
        fn supports(&self, _entry: &FileEntry) -> bool {
            true
        }
        fn supports_specificity(&self, _entry: &FileEntry) -> Option<u8> {
            Some(self.spec)
        }
        fn supported_extensions(&self) -> Vec<String> {
            self.exts.iter().map(|s| (*s).to_owned()).collect()
        }
        fn preview(&self, _entry: &FileEntry) -> Result<PreviewContent> {
            Ok(PreviewContent::MetadataOnly)
        }
    }

    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    mgr.register(Box::new(GateExtension {
        manifest: make_manifest(TEST_PREVIEW_GATE_ID, ExtensionKind::OfficialExtension),
        capability: Some(HostCapability::PreviewPanel),
    }))
    .unwrap();
    let mut prev_manifest = make_manifest("official.prevpool", ExtensionKind::OfficialExtension);
    prev_manifest.display_name = "预览池".into();
    mgr.register(Box::new(MultiPreviewExtension {
        manifest: prev_manifest,
        providers: vec![
            Arc::new(SpecPreviewProvider {
                id: "official.prev.generic_high",
                priority: 500,
                spec: 0,
                exts: &[],
            }),
            Arc::new(SpecPreviewProvider {
                id: "official.prev.cat_low",
                priority: 10,
                spec: 10,
                exts: &[],
            }),
            Arc::new(SpecPreviewProvider {
                id: "official.prev.exact_b",
                priority: 5,
                spec: 20,
                exts: &["png"],
            }),
            Arc::new(SpecPreviewProvider {
                id: "official.prev.exact_a",
                priority: 5,
                spec: 20,
                exts: &["png"],
            }),
        ],
    }))
    .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let img = sample_image_entry();
    assert_eq!(mgr.preview_provider_infos().len(), 4);
    assert_eq!(mgr.preview_candidates_for(&img).len(), 4);

    // Tie on specificity(20) and priority(5) -> smallest id wins.
    assert_eq!(
        mgr.resolve_preview_winner(&img, &[]),
        Some("official.prev.exact_a".into())
    );

    // Custom candidate with exact extension and higher priority beats static.
    let custom_high = PreviewProviderInfo {
        id: "official.custom.png_view".into(),
        extension_id: "official.custom".into(),
        extension_name: "自定义预览".into(),
        priority: 100,
        supported_extensions: vec!["PNG".into()],
    };
    assert_eq!(
        mgr.resolve_preview_winner(&img, std::slice::from_ref(&custom_high)),
        Some("official.custom.png_view".into())
    );

    // User route override beats specificity and priority across static + custom pool.
    mgr.set_preview_route(".PNG", Some("official.prev.generic_high".into()));
    assert_eq!(
        mgr.resolve_preview_winner(&img, std::slice::from_ref(&custom_high)),
        Some("official.prev.generic_high".into())
    );
    assert_eq!(
        mgr.preview_provider_for(&img).map(|p| p.id().to_owned()),
        Some("official.prev.generic_high".into())
    );

    // Clearing route restores normal ranking.
    mgr.set_preview_route("png", None);
    assert_eq!(
        mgr.resolve_preview_winner(&img, std::slice::from_ref(&custom_high)),
        Some("official.custom.png_view".into())
    );

    // Disabling PreviewPanel gate yields None.
    mgr.set_enabled(TEST_PREVIEW_GATE_ID, false).unwrap();
    assert_eq!(mgr.resolve_preview_winner(&img, &[custom_high]), None);
    assert!(mgr.preview_candidates_for(&img).is_empty());
}
