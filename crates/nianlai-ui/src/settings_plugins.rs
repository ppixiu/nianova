//! Two-level Plugins tab: compact metadata cards and rich per-plugin detail page.

use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, label::Label, switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianlai_ext_sdk::{ActionGroup, HostCapability};
use nianlai_ui_sdk::ExtensionUiContext;

use crate::design::{
    breadcrumb_back, chip, empty_state, plugin_icon_tile, section_header, separator, setting_row,
    status_badge, surface_card, tonal_button,
};
use crate::settings_hotkeys::render_hotkey_slot_card;
use crate::settings_window::SettingsView;

fn capability_label(cap: HostCapability) -> &'static str {
    match cap {
        HostCapability::PreviewPanel => "文件预览面板",
        HostCapability::AdvancedContextMenu => "右键高级菜单",
    }
}

impl SettingsView {
    pub(crate) fn render_plugins(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.active_plugin_id.clone() {
            None => self.render_plugins_list(cx).into_any_element(),
            Some(plugin_id) => self
                .render_plugin_detail(&plugin_id, window, cx)
                .into_any_element(),
        }
    }

    fn render_plugins_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;

        let statuses = self.controller.services().ext_manager.read().list_statuses();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .when(statuses.is_empty(), |el| {
                el.child(empty_state("暂无已安装插件", "当前未注册任何插件"))
            })
            .children(statuses.into_iter().enumerate().map(|(idx, status)| {
                let manifest = status.manifest;
                let toggle_id = manifest.id.clone();
                let detail_id = manifest.id.clone();
                let display_name_for_msg = manifest.display_name.clone();
                let custom_icon = self
                    .plugin_icon_cache
                    .get(&manifest.id)
                    .and_then(Clone::clone);
                let can_disable = manifest.can_disable;
                let enabled = status.enabled;

                surface_card(cx).id(("plugin-card", idx)).child(
                    div()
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
                                .gap_3()
                                .child(plugin_icon_tile(
                                    ("plugin-icon-tile", idx),
                                    manifest.icon_key.as_deref(),
                                    custom_icon,
                                    enabled,
                                    40.0,
                                    cx,
                                ))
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
                                                .child(
                                                    Label::new(manifest.display_name)
                                                        .id(("plugin-name-label", idx))
                                                        .text_sm()
                                                        .text_color(fg),
                                                )
                                                .child(status_badge(manifest.kind.label(), cx))
                                                .child(
                                                    Label::new(format!("v{}", manifest.version))
                                                        .id(("plugin-version-label", idx))
                                                        .text_xs()
                                                        .text_color(muted),
                                                )
                                                .when(!can_disable, |el| {
                                                    el.child(chip("核心必选", false, cx))
                                                }),
                                        )
                                        .child(
                                            Label::new(manifest.description)
                                                .id(("plugin-desc-label", idx))
                                                .text_xs()
                                                .text_color(muted)
                                                .whitespace_normal(),
                                        )
                                        .when_some(status.last_error, |el, err| {
                                            el.child(
                                                Label::new(format!("异常：{err}"))
                                                    .id(("plugin-error-label", idx))
                                                    .text_xs()
                                                    .text_color(danger),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Switch::new(("plugin-toggle", idx))
                                        .checked(enabled)
                                        .disabled(!can_disable)
                                        .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                                            this.toggle_plugin(
                                                &toggle_id,
                                                &display_name_for_msg,
                                                *checked,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    tonal_button(("plugin-detail-btn", idx), "详情 →", cx)
                                        .small()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_plugin_detail(detail_id.clone(), cx);
                                        })),
                                ),
                        ),
                )
            }))
    }

    fn render_plugin_detail(
        &mut self,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;

        let services = self.controller.services();
        let (status_opt, contributions, window_cmds, plugin_hotkeys) = {
            let mgr = services.ext_manager.read();
            let status = mgr
                .list_statuses()
                .into_iter()
                .find(|s| s.manifest.id == plugin_id);
            let contrib = mgr.describe_contributions(plugin_id);
            let win_cmds = services.ui_contributions.read().window_commands_for(plugin_id);
            let hk_slots: Vec<_> = mgr
                .all_hotkey_slots()
                .into_iter()
                .filter(|slot| slot.extension_id == plugin_id)
                .collect();
            (status, contrib, win_cmds, hk_slots)
        };

        let Some(status) = status_opt else {
            return div()
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div().flex().items_center().child(
                        breadcrumb_back("plugin-back-btn", "返回插件", cx)
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_plugins_list(cx);
                            })),
                    ),
                )
                .child(empty_state("未找到该插件", "该插件可能已卸载或未注册"))
                .into_any_element();
        };

        let manifest = status.manifest;
        let ext_id = manifest.id.clone();
        let toggle_id = manifest.id.clone();
        let display_name_for_msg = manifest.display_name.clone();
        let custom_icon = self
            .plugin_icon_cache
            .get(&ext_id)
            .and_then(Clone::clone);
        let can_disable = manifest.can_disable;
        let enabled = status.enabled;
        let active = status.active;
        let runtime_label = if status.last_error.is_some() {
            "加载异常"
        } else if active {
            "运行中"
        } else if enabled {
            "已启用（未激活）"
        } else {
            "已停用"
        };

        let custom_panel_el = if enabled {
            let factory = services
                .ui_contributions
                .read()
                .settings_panel_for(&ext_id);
            if let Some(factory) = factory {
                if let Ok(storage) = services.storage.for_extension(&ext_id) {
                    let ext_storage: Arc<dyn nianlai_ext_sdk::ExtensionStorage> = Arc::from(storage);
                    let (clipboard, notifier) = {
                        let mgr = services.ext_manager.read();
                        (mgr.clipboard_for(&ext_id), mgr.notifier_for(&ext_id))
                    };
                    let mgr_arc = Arc::clone(&services.ext_manager);
                    let ext_id_cb = ext_id.clone();
                    let ui_ctx = ExtensionUiContext::new(
                        ext_id.clone(),
                        ext_storage,
                        clipboard,
                        notifier,
                        Arc::new(move |app| {
                            mgr_arc.write().notify_settings_changed(&ext_id_cb);
                            app.refresh_windows();
                        }),
                    );
                    Some(factory.render_panel(&ui_ctx, window, cx))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let contrib = contributions.unwrap_or_default();
        let command_summary = if contrib.commands.is_empty() {
            "无".to_owned()
        } else {
            format!("{} 个", contrib.commands.len())
        };
        let search_summary = if contrib.search_providers.is_empty() {
            "无".to_owned()
        } else {
            format!("{} 个", contrib.search_providers.len())
        };
        let context_summary = if contrib.context_actions.is_empty() {
            "无".to_owned()
        } else {
            let adv = contrib
                .context_actions
                .iter()
                .filter(|(_, _, g)| *g == ActionGroup::Advanced)
                .count();
            let core = contrib.context_actions.len() - adv;
            if adv > 0 && core > 0 {
                format!("核心 {core} 个 · 高级 {adv} 个")
            } else if adv > 0 {
                format!("高级 {adv} 个")
            } else {
                format!("核心 {core} 个")
            }
        };
        let preview_summary = if contrib.preview_providers.is_empty() {
            "无".to_owned()
        } else {
            format!("{} 个", contrib.preview_providers.len())
        };
        let window_summary = if window_cmds.is_empty() {
            "无独立窗口".to_owned()
        } else {
            format!("有独立窗口（{} 个入口）", window_cmds.len())
        };

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div().flex().items_center().child(
                    breadcrumb_back("plugin-back-btn", "返回插件", cx)
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_plugins_list(cx);
                        })),
                ),
            )
            // Header card
            .child(
                surface_card(cx).id("plugin-detail-header-card").child(
                    div()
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
                                .gap_3()
                                .child(plugin_icon_tile(
                                    "plugin-detail-icon-tile",
                                    manifest.icon_key.as_deref(),
                                    custom_icon,
                                    enabled,
                                    48.0,
                                    cx,
                                ))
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
                                                .child(
                                                    Label::new(manifest.display_name)
                                                        .id("plugin-detail-title")
                                                        .text_base()
                                                        .text_color(fg),
                                                )
                                                .child(status_badge(manifest.kind.label(), cx))
                                                .child(
                                                    Label::new(format!("v{}", manifest.version))
                                                        .id("plugin-detail-version")
                                                        .text_xs()
                                                        .text_color(muted),
                                                ),
                                        )
                                        .child(
                                            Label::new(manifest.description)
                                                .id("plugin-detail-desc")
                                                .text_xs()
                                                .text_color(muted)
                                                .whitespace_normal(),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_end()
                                .gap_1()
                                .child(
                                    Switch::new("plugin-detail-toggle")
                                        .checked(enabled)
                                        .disabled(!can_disable)
                                        .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                                            this.toggle_plugin(
                                                &toggle_id,
                                                &display_name_for_msg,
                                                *checked,
                                                cx,
                                            );
                                        })),
                                )
                                .when(!can_disable, |el| el.child(chip("核心必选", false, cx))),
                        ),
                ),
            )
            // Card 1: Basic info & permissions
            .child(
                surface_card(cx)
                    .id("plugin-detail-info-card")
                    .child(section_header("基本信息与权限", cx))
                    .child(setting_row(
                        "plugin-info-id",
                        "插件 ID",
                        None,
                        Label::new(ext_id)
                            .id("plugin-info-id-val")
                            .text_xs()
                            .text_color(muted),
                        cx,
                    ))
                    .child(setting_row(
                        "plugin-info-api",
                        "契约版本",
                        None,
                        Label::new(format!("API v{}", manifest.api_version))
                            .id("plugin-info-api-val")
                            .text_xs()
                            .text_color(muted),
                        cx,
                    ))
                    .child(setting_row(
                        "plugin-info-status",
                        "运行状态",
                        None,
                        status_badge(runtime_label, cx),
                        cx,
                    ))
                    .when_some(status.last_error, |el, err| {
                        el.child(
                            Label::new(format!("异常信息：{err}"))
                                .id("plugin-detail-error")
                                .text_xs()
                                .text_color(danger)
                                .whitespace_normal(),
                        )
                    })
                    .child(separator())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                Label::new("所需权限")
                                    .id("plugin-info-perms-label")
                                    .text_xs()
                                    .text_color(fg),
                            )
                            .child(if manifest.permissions.is_empty() {
                                Label::new("未声明额外权限")
                                    .id("plugin-info-perms-empty")
                                    .text_xs()
                                    .text_color(muted)
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(
                                        manifest
                                            .permissions
                                            .into_iter()
                                            .map(|perm| chip(perm.label(), false, cx)),
                                    )
                                    .into_any_element()
                            }),
                    ),
            )
            // Card 2: Contribution summary & standalone windows
            .child(
                surface_card(cx)
                    .id("plugin-detail-contrib-card")
                    .child(section_header("贡献点总览", cx))
                    .child(setting_row(
                        "plugin-contrib-cmd",
                        "命令",
                        None,
                        chip(command_summary, false, cx),
                        cx,
                    ))
                    .child(setting_row(
                        "plugin-contrib-search",
                        "搜索提供者",
                        None,
                        chip(search_summary, false, cx),
                        cx,
                    ))
                    .child(setting_row(
                        "plugin-contrib-ctx",
                        "右键动作",
                        None,
                        chip(context_summary, false, cx),
                        cx,
                    ))
                    .child(setting_row(
                        "plugin-contrib-preview",
                        "预览处理器",
                        None,
                        chip(preview_summary, false, cx),
                        cx,
                    ))
                    .child(setting_row(
                        "plugin-contrib-cap",
                        "能力域",
                        None,
                        if contrib.capabilities.is_empty() {
                            chip("无", false, cx).into_any_element()
                        } else {
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_1()
                                .children(
                                    contrib
                                        .capabilities
                                        .into_iter()
                                        .map(|cap| status_badge(capability_label(cap), cx)),
                                )
                                .into_any_element()
                        },
                        cx,
                    ))
                    .child(separator())
                    .child(setting_row(
                        "plugin-contrib-windows",
                        "独立窗口",
                        (!window_cmds.is_empty())
                            .then(|| window_cmds.join("、").into()),
                        status_badge(window_summary, cx),
                        cx,
                    )),
            )
            // Card 3: Inline hotkey slots (shared component)
            .child(
                surface_card(cx)
                    .id("plugin-detail-hotkeys-card")
                    .child(section_header("快捷键槽位", cx))
                    .when(plugin_hotkeys.is_empty(), |el| {
                        el.child(
                            Label::new("该插件未声明全局快捷键")
                                .id("plugin-detail-hotkeys-empty")
                                .text_xs()
                                .text_color(muted),
                        )
                    })
                    .children(plugin_hotkeys.into_iter().enumerate().map(|(idx, slot)| {
                        let os_error = self.controller.os_hotkey_error(&slot.id);
                        let is_capturing = self.capturing_hotkey_id.as_deref() == Some(&slot.id);
                        render_hotkey_slot_card(slot, os_error, is_capturing, "plugin-hk", idx, cx)
                    })),
            )
            // Card 4: Plugin-owned settings panel
            .child(
                surface_card(cx)
                    .id("plugin-detail-settings-card")
                    .child(section_header("插件专用设置", cx))
                    .child(if !enabled {
                        Label::new("启用插件后可查看专用设置界面")
                            .id("plugin-settings-disabled")
                            .text_xs()
                            .text_color(muted)
                            .into_any_element()
                    } else if let Some(panel) = custom_panel_el {
                        panel
                    } else {
                        Label::new("该插件无专用设置界面")
                            .id("plugin-settings-empty")
                            .text_xs()
                            .text_color(muted)
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }
}
