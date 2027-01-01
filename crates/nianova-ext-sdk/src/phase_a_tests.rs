use super::*;
use serde_json::json;

fn base_item() -> SearchResultItem {
    SearchResultItem {
        id: "plugin:42".into(),
        title: "示例结果".into(),
        subtitle: "来自插件".into(),
        kind_label: "工具".into(),
        icon_key: Some("star".into()),
        file_entry: None,
        command_id: Some("plugin.run".into()),
        payload: Some("{\"x\":1}".into()),
        score: 123,
        is_top_row: true,
        source_name: "测试插件".into(),
        placement: Some(SearchResultPlacement::Top),
        secondary_actions: vec![
            SearchResultAction {
                id: "act.primary".into(),
                label: "主操作".into(),
                command_id: "plugin.primary".into(),
                payload: Some("--flag=1".into()),
                is_danger: false,
            },
            SearchResultAction {
                id: "act.danger".into(),
                label: "危险操作".into(),
                command_id: "plugin.danger".into(),
                payload: None,
                is_danger: true,
            },
        ],
    }
}

#[test]
fn search_result_placement_default_is_ranked() {
    assert_eq!(
        SearchResultPlacement::default(),
        SearchResultPlacement::Ranked
    );
}

#[test]
fn search_result_item_json_missing_phase_a_fields_uses_defaults() {
    let legacy = json!({
        "id": "legacy:1",
        "title": "旧条目",
        "subtitle": "兼容测试",
        "kind_label": "应用",
        "icon_key": null,
        "file_entry": null,
        "command_id": null,
        "payload": null,
        "score": 50,
        "is_top_row": false,
        "source_name": "legacy"
    });
    let item: SearchResultItem = serde_json::from_value(legacy).unwrap();
    assert_eq!(item.placement, None);
    assert!(item.secondary_actions.is_empty());

    // Explicit null placement is also accepted and maps to None.
    let explicit_null = json!({
        "id": "legacy:2",
        "title": "t",
        "subtitle": "",
        "kind_label": "",
        "score": 0,
        "is_top_row": false,
        "source_name": "s",
        "placement": null
    });
    let item2: SearchResultItem = serde_json::from_value(explicit_null).unwrap();
    assert_eq!(item2.placement, None);
    assert!(item2.secondary_actions.is_empty());
}

#[test]
fn search_result_item_json_round_trips_placement_and_secondary_actions() {
    for (variant, wire_name) in [
        (SearchResultPlacement::Top, "Top"),
        (SearchResultPlacement::Ranked, "Ranked"),
        (SearchResultPlacement::Bottom, "Bottom"),
    ] {
        let mut item = base_item();
        item.placement = Some(variant);
        item.secondary_actions.push(SearchResultAction {
            id: "act.bottom".into(),
            label: "底部".into(),
            command_id: "plugin.bottom".into(),
            payload: None,
            is_danger: false,
        });
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value["placement"], wire_name);
        assert_eq!(
            value["secondary_actions"][0]["command_id"],
            "plugin.primary"
        );
        assert_eq!(value["secondary_actions"][1]["is_danger"], true);
        assert_eq!(
            value["secondary_actions"][1]["payload"],
            serde_json::Value::Null
        );

        let decoded: SearchResultItem = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, item);
    }

    // placement=None is skipped in appearance but must round-trip back to None.
    let mut none_item = base_item();
    none_item.placement = None;
    none_item.secondary_actions = Vec::new();
    let json_str = serde_json::to_string(&none_item).unwrap();
    let decoded: SearchResultItem = serde_json::from_str(&json_str).unwrap();
    assert_eq!(decoded, none_item);
}
