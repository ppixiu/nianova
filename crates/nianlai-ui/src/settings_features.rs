//! Two-level Features tab: Hotkeys, Context Menu Policy, and Preview Arbitration.

use std::collections::{BTreeMap, HashSet};

use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, label::Label};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianlai_ext_sdk::{
    ContextActionSort, ContextMenuPolicy, HostCapability, PreviewProviderInfo,
    ResolvedContextAction,
};
use nianlai_ui_sdk::UiPreviewViewInfo;

use crate::design::{
    breadcrumb_back, chip, empty_state, ghost_button, primary_button, secondary_button,
    section_header, separator, setting_row, status_badge, surface_card, tonal_button,
};
use crate::settings_hotkeys::{group_hotkey_slots_by_extension, render_hotkey_slot_card};
use crate::settings_window::SettingsView;

/// Level-2 sub-pages inside the Features (`功能`) settings tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FeatureSubPage {
    Hotkeys,
    ContextMenu,
    Preview,
}

/// Unified metadata record covering both static preview providers and custom UI preview views.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewCandidateItem {
    pub id: String,
    pub extension_id: String,
    pub extension_name: String,
    pub priority: i32,
    pub is_custom_view: bool,
    pub supported_extensions: Vec<String>,
}

/// Preview candidates grouped under one normalized file extension (without leading dot).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtensionCandidateGroup {
    pub ext: String,
    pub candidates: Vec<PreviewCandidateItem>,
    pub selected_route: Option<String>,
    pub is_contested: bool,
}

/// Toggles membership of `action_id` inside `policy.pinned_action_ids`.
pub(crate) fn toggle_pinned_action(
    policy: &ContextMenuPolicy,
    action_id: &str,
) -> ContextMenuPolicy {
    let mut next = policy.clone();
    if let Some(pos) = next.pinned_action_ids.iter().position(|id| id == action_id) {
        next.pinned_action_ids.remove(pos);
    } else {
        next.pinned_action_ids.push(action_id.to_owned());
    }
    next
}

/// Moves a pinned action up (`delta < 0`) or down (`delta > 0`) within `pinned_action_ids`.
pub(crate) fn move_pinned_action(
    policy: &ContextMenuPolicy,
    action_id: &str,
    delta: isize,
) -> ContextMenuPolicy {
    let mut next = policy.clone();
    let Some(pos) = next.pinned_action_ids.iter().position(|id| id == action_id) else {
        return next;
    };
    let target =
        (pos as isize + delta).clamp(0, next.pinned_action_ids.len() as isize - 1) as usize;
    if target != pos {
        next.pinned_action_ids.swap(pos, target);
    }
    next
}

/// Groups resolved context-menu actions by owning plugin while preserving encounter order.
pub(crate) fn group_resolved_actions_by_extension(
    actions: Vec<ResolvedContextAction>,
) -> Vec<(String, Vec<ResolvedContextAction>)> {
    let mut groups: Vec<(String, String, Vec<ResolvedContextAction>)> = Vec::new();
    for item in actions {
        if let Some((_, _, list)) = groups
            .iter_mut()
            .find(|(ext_id, _, _)| ext_id == &item.extension_id)
        {
            list.push(item);
        } else {
            groups.push((
                item.extension_id.clone(),
                item.extension_name.clone(),
                vec![item],
            ));
        }
    }
    groups
        .into_iter()
        .map(|(_, ext_name, list)| (ext_name, list))
        .collect()
}

/// Merges static providers and custom UI preview views into normalized per-extension groups.
///
/// Extensions with at least 2 distinct handlers are flagged `is_contested = true` and sorted first.
pub(crate) fn build_preview_extension_groups(
    candidates: &[PreviewCandidateItem],
    routes: &BTreeMap<String, String>,
) -> Vec<ExtensionCandidateGroup> {
    let mut by_ext: BTreeMap<String, Vec<PreviewCandidateItem>> = BTreeMap::new();
    for candidate in candidates {
        let mut seen_for_candidate = HashSet::new();
        for raw_ext in &candidate.supported_extensions {
            let norm = raw_ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if norm.is_empty() || !seen_for_candidate.insert(norm.clone()) {
                continue;
            }
            let list = by_ext.entry(norm).or_default();
            if !list.iter().any(|existing| existing.id == candidate.id) {
                list.push(candidate.clone());
            }
        }
    }

    let mut groups: Vec<ExtensionCandidateGroup> = by_ext
        .into_iter()
        .map(|(ext, mut list)| {
            list.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
            let is_contested = list.len() >= 2;
            let selected_route = routes.get(&ext).cloned();
            ExtensionCandidateGroup {
                ext,
                candidates: list,
                selected_route,
                is_contested,
            }
        })
        .collect();

    groups.sort_by(|a, b| {
        b.is_contested
            .cmp(&a.is_contested)
            .then_with(|| a.ext.cmp(&b.ext))
    });
    groups
}

/// Groups preview handlers by owning plugin while preserving encounter order.
pub(crate) fn group_preview_handlers_by_extension(
    candidates: Vec<PreviewCandidateItem>,
) -> Vec<(String, Vec<PreviewCandidateItem>)> {
    let mut groups: Vec<(String, String, Vec<PreviewCandidateItem>)> = Vec::new();
    for item in candidates {
        if let Some((_, _, list)) = groups
            .iter_mut()
            .find(|(ext_id, _, _)| ext_id == &item.extension_id)
        {
            list.push(item);
        } else {
            groups.push((
                item.extension_id.clone(),
                item.extension_name.clone(),
                vec![item],
            ));
        }
    }
    groups
        .into_iter()
        .map(|(_, ext_name, list)| (ext_name, list))
        .collect()
}

fn collect_preview_candidates(
    static_infos: Vec<PreviewProviderInfo>,
    custom_infos: Vec<UiPreviewViewInfo>,
) -> Vec<PreviewCandidateItem> {
    let mut items: Vec<PreviewCandidateItem> = static_infos
        .into_iter()
        .map(|info| PreviewCandidateItem {
            id: info.id,
            extension_id: info.extension_id,
            extension_name: info.extension_name,
            priority: info.priority,
            is_custom_view: false,
            supported_extensions: info.supported_extensions,
        })
        .collect();
    items.extend(custom_infos.into_iter().map(|info| PreviewCandidateItem {
        id: info.id,
        extension_id: info.extension_id,
        extension_name: info.extension_name,
        priority: info.priority,
        is_custom_view: true,
        supported_extensions: info.supported_extensions,
    }));
    items.sort_by(|a, b| {
        a.extension_name
            .cmp(&b.extension_name)
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| a.id.cmp(&b.id))
    });
    items
}

impl SettingsView {
    pub(crate) fn render_features(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.active_feature_page {
            None => self.render_features_overview(cx).into_any_element(),
            Some(FeatureSubPage::Hotkeys) => self.render_features_hotkeys(cx).into_any_element(),
            Some(FeatureSubPage::ContextMenu) => {
                self.render_features_context_menu(cx).into_any_element()
            }
            Some(FeatureSubPage::Preview) => self.render_features_preview(cx).into_any_element(),
        }
    }

    fn render_features_overview(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let danger = theme.danger;

        let services = self.controller.services();
        let hotkey_os_errors = self.controller.os_hotkey_errors().len();
        let (
            hotkey_total,
            hotkey_enabled,
            hotkey_conflicts,
            ctx_gate_active,
            ctx_total,
            ctx_pinned,
            preview_gate_active,
            preview_total,
            preview_contested,
        ) = {
            let mgr = services.ext_manager.read();
            let slots = mgr.all_hotkey_slots();
            let hk_total = slots.len();
            let hk_enabled = slots.iter().filter(|s| s.extension_enabled).count();
            let hk_conflicts = slots
                .iter()
                .filter(|s| s.extension_enabled && s.conflict_with.is_some())
                .count();

            let ctx_active = mgr.has_capability(HostCapability::AdvancedContextMenu);
            let ctx_actions = mgr.all_registered_advanced_actions();
            let ctx_pin_count = mgr.context_menu_policy().pinned_action_ids.len();

            let prev_active = mgr.has_capability(HostCapability::PreviewPanel);
            let static_infos = mgr.preview_provider_infos();
            let custom_infos = services
                .ui_contributions
                .read()
                .preview_views_info(|id| mgr.is_active(id));
            let candidates = collect_preview_candidates(static_infos, custom_infos);
            let groups = build_preview_extension_groups(&candidates, mgr.preview_routes());
            let contested = groups.iter().filter(|g| g.is_contested).count();

            (
                hk_total,
                hk_enabled,
                hk_conflicts,
                ctx_active,
                ctx_actions.len(),
                ctx_pin_count,
                prev_active,
                candidates.len(),
                contested,
            )
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                surface_card(cx).id("feature-summary-hotkeys").child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(section_header("快捷键", cx))
                                        .child(status_badge(
                                            format!("{hotkey_enabled} / {hotkey_total} 已启用"),
                                            cx,
                                        ))
                                        .when(hotkey_conflicts > 0, |el| {
                                            el.child(
                                                Label::new(format!("{hotkey_conflicts} 处冲突"))
                                                    .id("feature-hotkeys-conflict-count")
                                                    .text_xs()
                                                    .text_color(danger),
                                            )
                                        })
                                        .when(hotkey_os_errors > 0, |el| {
                                            el.child(
                                                Label::new(format!(
                                                    "{hotkey_os_errors} 项注册失败"
                                                ))
                                                .id("feature-hotkeys-oserr-count")
                                                .text_xs()
                                                .text_color(danger),
                                            )
                                        }),
                                )
                                .child(
                                    Label::new(
                                        "集中查看所有插件声明的全局快捷键、冲突检测与恢复默认。",
                                    )
                                    .id("feature-hotkeys-desc")
                                    .text_xs()
                                    .text_color(muted)
                                    .whitespace_normal(),
                                ),
                        )
                        .child(
                            tonal_button("feat-open-hotkeys", "配置 →", cx)
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_feature_page(FeatureSubPage::Hotkeys, cx);
                                })),
                        ),
                ),
            )
            .child(
                surface_card(cx).id("feature-summary-context-menu").child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(section_header("右键菜单", cx))
                                        .child(status_badge(
                                            if ctx_gate_active {
                                                "高级菜单已开启"
                                            } else {
                                                "高级菜单未开启"
                                            },
                                            cx,
                                        ))
                                        .child(chip(
                                            format!("{ctx_total} 项动作 · {ctx_pinned} 项置顶"),
                                            false,
                                            cx,
                                        )),
                                )
                                .child(
                                    Label::new(
                                        "编排右键高级菜单的置顶顺序与插件子菜单内动作排序方式。",
                                    )
                                    .id("feature-ctx-desc")
                                    .text_xs()
                                    .text_color(muted)
                                    .whitespace_normal(),
                                ),
                        )
                        .child(
                            tonal_button("feat-open-context-menu", "配置 →", cx)
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_feature_page(FeatureSubPage::ContextMenu, cx);
                                })),
                        ),
                ),
            )
            .child(
                surface_card(cx).id("feature-summary-preview").child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(section_header("文件预览", cx))
                                        .child(status_badge(
                                            if preview_gate_active {
                                                "预览面板已开启"
                                            } else {
                                                "预览面板未开启"
                                            },
                                            cx,
                                        ))
                                        .child(chip(
                                            format!(
                                                "{preview_total} 个处理器 · {preview_contested} 个竞争后缀"
                                            ),
                                            false,
                                            cx,
                                        )),
                                )
                                .child(
                                    Label::new(
                                        "查看已注册的预览处理器，并为多插件竞争的文件后缀指定默认方案。",
                                    )
                                    .id("feature-preview-desc")
                                    .text_xs()
                                    .text_color(muted)
                                    .whitespace_normal(),
                                ),
                        )
                        .child(
                            tonal_button("feat-open-preview", "配置 →", cx)
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_feature_page(FeatureSubPage::Preview, cx);
                                })),
                        ),
                ),
            )
    }

    fn render_features_hotkeys(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let os_errors = self.controller.os_hotkey_errors();
        let os_error_count = os_errors.len();
        let slots = self
            .controller
            .services()
            .ext_manager
            .read()
            .all_hotkey_slots();
        let grouped = group_hotkey_slots_by_extension(slots);

        let mut flat_idx = 0usize;
        let mut sections = Vec::with_capacity(grouped.len());
        for (g_idx, (ext_name, group_slots)) in grouped.into_iter().enumerate() {
            let mut cards = Vec::with_capacity(group_slots.len());
            for slot in group_slots {
                let os_error = os_errors.get(&slot.id).cloned();
                let is_capturing = self.capturing_hotkey_id.as_deref() == Some(&slot.id);
                cards.push(render_hotkey_slot_card(
                    slot,
                    os_error,
                    is_capturing,
                    "feat-hk",
                    flat_idx,
                    cx,
                ));
                flat_idx += 1;
            }
            sections.push(
                div()
                    .id(("feat-hk-group", g_idx))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section_header(ext_name, cx))
                    .children(cards),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        breadcrumb_back("features-back-btn", "返回功能", cx)
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_feature_overview(cx);
                            })),
                    ),
            )
            .when(os_error_count > 0, |el| {
                el.child(
                    div()
                        .id("feat-hotkeys-os-warning")
                        .px_3p5()
                        .py_2p5()
                        .rounded(px(12.0))
                        .bg(danger.opacity(0.08))
                        .border_1()
                        .border_color(danger.opacity(0.28))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            Label::new(format!(
                                "有 {os_error_count} 项快捷键已被其他程序占用，可释放后重试或点击“修改”更换键位"
                            ))
                            .id("feat-hotkeys-os-warning-text")
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(danger)
                            .whitespace_normal(),
                        )
                        .child(
                            div().flex_shrink_0().child(
                                tonal_button("feat-hotkeys-retry-all", "全部重试", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.retry_all_failed_hotkeys(cx);
                                    })),
                            ),
                        ),
                )
            })
            .child(
                Label::new(
                    "点击“修改”后直接按下新的组合键；录制时会暂时释放本应用已绑定的快捷键以检测冲突。停用插件的按键不会占用系统快捷键。",
                )
                .id("feat-hotkeys-intro")
                .text_xs()
                .text_color(muted)
                .whitespace_normal(),
            )
            .when(sections.is_empty(), |el| {
                el.child(empty_state(
                    "暂无全局快捷键",
                    "当前没有任何插件声明全局快捷键",
                ))
            })
            .children(sections)
    }

    fn render_features_context_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let bg = theme.background;

        let (gate_active, policy, all_actions) = {
            let mgr = self.controller.services().ext_manager.read();
            (
                mgr.has_capability(HostCapability::AdvancedContextMenu),
                mgr.context_menu_policy().clone(),
                mgr.all_registered_advanced_actions(),
            )
        };

        let action_by_id: BTreeMap<String, ResolvedContextAction> = all_actions
            .iter()
            .map(|item| (item.action.id.clone(), item.clone()))
            .collect();
        let pinned_ids = policy.pinned_action_ids.clone();
        let pinned_len = pinned_ids.len();
        let grouped = group_resolved_actions_by_extension(all_actions);

        let policy_order_priority = {
            let mut next = policy.clone();
            next.sort_mode = ContextActionSort::Order;
            next
        };
        let policy_order_label = {
            let mut next = policy.clone();
            next.sort_mode = ContextActionSort::Label;
            next
        };
        let is_priority_order = policy.sort_mode != ContextActionSort::Label;

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div().flex().items_center().child(
                    breadcrumb_back("features-back-btn", "返回功能", cx)
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_feature_overview(cx);
                        })),
                ),
            )
            .child(
                surface_card(cx).id("feat-ctx-policy-card").child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(section_header("高级菜单状态", cx))
                                .child(status_badge(
                                    if gate_active {
                                        "能力闸门已开启"
                                    } else {
                                        "能力闸门未开启"
                                    },
                                    cx,
                                )),
                        )
                        .child(
                            Label::new(if gate_active {
                                "右键菜单会按插件子菜单分组展示高级动作，已置顶动作会平铺在上方。"
                            } else {
                                "请在「插件」页面启用提供右键高级菜单能力的插件以显示高级操作。"
                            })
                            .id("feat-ctx-gate-hint")
                            .text_xs()
                            .text_color(muted)
                            .whitespace_normal(),
                        ),
                )
                .child(separator())
                .child(setting_row(
                    "feat-ctx-order-row",
                    "插件子菜单内排序",
                    Some("控制各插件子菜单内部动作的排列顺序".into()),
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            if is_priority_order {
                                primary_button("ctx-order-priority", "默认优先级", cx)
                            } else {
                                secondary_button("ctx-order-priority", "默认优先级", cx)
                            }
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.save_context_menu_policy(policy_order_priority.clone(), cx);
                            })),
                        )
                        .child(
                            if !is_priority_order {
                                primary_button("ctx-order-label", "按名称排序", cx)
                            } else {
                                secondary_button("ctx-order-label", "按名称排序", cx)
                            }
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.save_context_menu_policy(policy_order_label.clone(), cx);
                            })),
                        ),
                    cx,
                )),
            )
            .child(
                surface_card(cx)
                    .id("feat-ctx-pinned-card")
                    .child(section_header(format!("已置顶操作（{pinned_len}）"), cx))
                    .when(pinned_ids.is_empty(), |el| {
                        el.child(
                            Label::new("暂无置顶操作。在下方动作列表中点击“置顶”，即可将该动作平铺显示在右键菜单上方。")
                                .id("feat-ctx-pinned-empty")
                                .text_xs()
                                .text_color(muted)
                                .whitespace_normal(),
                        )
                    })
                    .children(pinned_ids.into_iter().enumerate().map(|(idx, action_id)| {
                        let resolved = action_by_id.get(&action_id);
                        let title = resolved
                            .map(|r| r.action.label.clone())
                            .unwrap_or_else(|| action_id.clone());
                        let source = resolved
                            .map(|r| r.extension_name.clone())
                            .unwrap_or_else(|| "插件未启用".to_owned());
                        let policy_up = move_pinned_action(&policy, &action_id, -1);
                        let policy_down = move_pinned_action(&policy, &action_id, 1);
                        let policy_unpin = toggle_pinned_action(&policy, &action_id);

                        div()
                            .id(("ctx-pinned-row", idx))
                            .px_3()
                            .py_2()
                            .rounded(px(12.0))
                            .bg(bg)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Label::new(title)
                                            .id(("ctx-pinned-title", idx))
                                            .text_sm()
                                            .text_color(fg),
                                    )
                                    .child(chip(source, false, cx)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        ghost_button(("ctx-pin-up", idx), "上移", cx)
                                            .xsmall()
                                            .disabled(idx == 0)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.save_context_menu_policy(
                                                    policy_up.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        ghost_button(("ctx-pin-down", idx), "下移", cx)
                                            .xsmall()
                                            .disabled(idx + 1 >= pinned_len)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.save_context_menu_policy(
                                                    policy_down.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        secondary_button(("ctx-unpin", idx), "取消置顶", cx)
                                            .xsmall()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.save_context_menu_policy(
                                                    policy_unpin.clone(),
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                    })),
            )
            .child(
                surface_card(cx)
                    .id("feat-ctx-all-actions-card")
                    .child(section_header("全部高级动作", cx))
                    .when(grouped.is_empty(), |el| {
                        el.child(empty_state(
                            "暂无高级右键动作",
                            "启用向右键菜单注册高级动作的插件后将在此显示",
                        ))
                    })
                    .children(grouped.into_iter().enumerate().map(|(g_idx, (ext_name, list))| {
                        div()
                            .id(("ctx-all-group", g_idx))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .when(g_idx > 0, |el| el.child(separator()))
                            .child(
                                Label::new(ext_name)
                                    .id(("ctx-all-group-name", g_idx))
                                    .text_xs()
                                    .text_color(muted),
                            )
                            .children(list.into_iter().enumerate().map(|(a_idx, item)| {
                                let row_idx = g_idx * 1000 + a_idx;
                                let is_pinned = item.pinned;
                                let next_policy = toggle_pinned_action(&policy, &item.action.id);
                                div()
                                    .id(("ctx-action-row", row_idx))
                                    .px_3()
                                    .py_2()
                                    .rounded(px(12.0))
                                    .bg(bg)
                                    .border_1()
                                    .border_color(border)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                Label::new(item.action.label)
                                                    .id(("ctx-action-label", row_idx))
                                                    .text_sm()
                                                    .text_color(fg),
                                            )
                                            .child(
                                                Label::new(format!(
                                                    "ID：{} · 来源：{}",
                                                    item.action.id, item.action.source_name
                                                ))
                                                .id(("ctx-action-meta", row_idx))
                                                .text_xs()
                                                .text_color(muted),
                                            ),
                                    )
                                    .child(
                                        if is_pinned {
                                            primary_button(
                                                ("ctx-pin-toggle", row_idx),
                                                "已置顶",
                                                cx,
                                            )
                                        } else {
                                            secondary_button(
                                                ("ctx-pin-toggle", row_idx),
                                                "置顶",
                                                cx,
                                            )
                                        }
                                        .xsmall()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.save_context_menu_policy(next_policy.clone(), cx);
                                        })),
                                    )
                            }))
                    })),
            )
    }

    fn render_features_preview(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let bg = theme.background;

        let services = self.controller.services();
        let (gate_active, candidates, routes) = {
            let mgr = services.ext_manager.read();
            let static_infos = mgr.preview_provider_infos();
            let custom_infos = services
                .ui_contributions
                .read()
                .preview_views_info(|id| mgr.is_active(id));
            (
                mgr.has_capability(HostCapability::PreviewPanel),
                collect_preview_candidates(static_infos, custom_infos),
                mgr.preview_routes().clone(),
            )
        };

        let ext_groups = build_preview_extension_groups(&candidates, &routes);
        let contested_groups: Vec<ExtensionCandidateGroup> =
            ext_groups.into_iter().filter(|g| g.is_contested).collect();
        let handler_groups = group_preview_handlers_by_extension(candidates);

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div().flex().items_center().child(
                    breadcrumb_back("features-back-btn", "返回功能", cx)
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_feature_overview(cx);
                        })),
                ),
            )
            .child(
                surface_card(cx)
                    .id("feat-preview-gate-card")
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(section_header("预览面板状态", cx))
                            .child(status_badge(
                                if gate_active {
                                    "能力闸门已开启"
                                } else {
                                    "能力闸门未开启"
                                },
                                cx,
                            )),
                    )
                    .child(
                        Label::new("默认策略：用户指定后缀 > 匹配特异性 > 优先级 > ID")
                            .id("feat-preview-rule-hint")
                            .text_xs()
                            .text_color(muted)
                            .whitespace_normal(),
                    ),
            )
            .child(
                surface_card(cx)
                    .id("feat-preview-contested-card")
                    .child(section_header("多插件竞争的后缀", cx))
                    .when(contested_groups.is_empty(), |el| {
                        el.child(
                            Label::new("当前无多插件竞争的文件后缀。")
                                .id("feat-preview-no-conflicts")
                                .text_xs()
                                .text_color(muted),
                        )
                    })
                    .children(
                        contested_groups
                            .into_iter()
                            .enumerate()
                            .map(|(g_idx, group)| {
                                let ext_auto = group.ext.clone();
                                let auto_selected = group.selected_route.is_none();
                                div()
                                    .id(("preview-contested-row", g_idx))
                                    .p_3()
                                    .rounded(px(12.0))
                                    .bg(bg)
                                    .border_1()
                                    .border_color(border)
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Label::new(format!(".{}", group.ext))
                                                    .id(("preview-contested-ext", g_idx))
                                                    .text_sm()
                                                    .text_color(fg),
                                            )
                                            .child(status_badge(
                                                format!("{} 个候选", group.candidates.len()),
                                                cx,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .id(("preview-route-auto", g_idx))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.save_preview_route(
                                                            &ext_auto, None, cx,
                                                        );
                                                    }))
                                                    .child(chip("自动策略", auto_selected, cx)),
                                            )
                                            .children(
                                                group.candidates.into_iter().enumerate().map(
                                                    |(c_idx, cand)| {
                                                        let selected =
                                                            group.selected_route.as_deref()
                                                                == Some(cand.id.as_str());
                                                        let ext_for_click = group.ext.clone();
                                                        let id_for_click = cand.id.clone();
                                                        let kind_label = if cand.is_custom_view {
                                                            "界面"
                                                        } else {
                                                            "数据"
                                                        };
                                                        let chip_label = format!(
                                                            "{} · {} (P{})",
                                                            cand.extension_name,
                                                            kind_label,
                                                            cand.priority
                                                        );
                                                        div()
                                                            .id((
                                                                "preview-route-cand",
                                                                g_idx * 100 + c_idx,
                                                            ))
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.save_preview_route(
                                                                        &ext_for_click,
                                                                        Some(id_for_click.clone()),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(chip(chip_label, selected, cx))
                                                    },
                                                ),
                                            ),
                                    )
                            }),
                    ),
            )
            .child(
                surface_card(cx)
                    .id("feat-preview-handlers-card")
                    .child(section_header("全部已注册预览处理器", cx))
                    .when(handler_groups.is_empty(), |el| {
                        el.child(empty_state(
                            "暂无预览处理器",
                            "启用提供文件预览能力的插件后将在此显示",
                        ))
                    })
                    .children(handler_groups.into_iter().enumerate().map(
                        |(g_idx, (ext_name, handlers))| {
                            div()
                                .id(("preview-handler-group", g_idx))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .when(g_idx > 0, |el| el.child(separator()))
                                .child(
                                    Label::new(ext_name)
                                        .id(("preview-handler-group-name", g_idx))
                                        .text_xs()
                                        .text_color(muted),
                                )
                                .children(handlers.into_iter().enumerate().map(
                                    |(h_idx, handler)| {
                                        let row_idx = g_idx * 1000 + h_idx;
                                        let kind_label = if handler.is_custom_view {
                                            "界面"
                                        } else {
                                            "数据"
                                        };
                                        div()
                                            .id(("preview-handler-row", row_idx))
                                            .px_3()
                                            .py_2()
                                            .rounded(px(12.0))
                                            .bg(bg)
                                            .border_1()
                                            .border_color(border)
                                            .flex()
                                            .flex_col()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        Label::new(handler.id)
                                                            .id(("preview-handler-id", row_idx))
                                                            .text_xs()
                                                            .text_color(fg),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .gap_1p5()
                                                            .child(status_badge(kind_label, cx))
                                                            .child(chip(
                                                                format!(
                                                                    "优先级 {}",
                                                                    handler.priority
                                                                ),
                                                                false,
                                                                cx,
                                                            )),
                                                    ),
                                            )
                                            .when(!handler.supported_extensions.is_empty(), |el| {
                                                el.child(div().flex().flex_wrap().gap_1().children(
                                                    handler.supported_extensions.into_iter().map(
                                                        |ext| {
                                                            let clean =
                                                                ext.trim().trim_start_matches('.');
                                                            chip(format!(".{clean}"), false, cx)
                                                        },
                                                    ),
                                                ))
                                            })
                                    },
                                ))
                        },
                    )),
            )
    }
}
