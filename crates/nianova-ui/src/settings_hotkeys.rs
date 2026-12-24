//! Shared inline hotkey recorder card reused by both Features -> Hotkeys and Plugin Detail.

use gpui_kit::component::{ActiveTheme as _, Sizable as _, label::Label};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianova_ext_sdk::HotkeySlotInfo;

use crate::design::{
    design_tokens, ghost_button, kbd, outlined_card, secondary_button, status_badge, surface_card,
    tonal_button,
};
use crate::settings_window::SettingsView;

/// Groups hotkey slots by owning plugin while preserving encounter order.
pub(crate) fn group_hotkey_slots_by_extension(
    slots: Vec<HotkeySlotInfo>,
) -> Vec<(String, Vec<HotkeySlotInfo>)> {
    let mut groups: Vec<(String, String, Vec<HotkeySlotInfo>)> = Vec::new();
    for slot in slots {
        if let Some((_, _, list)) = groups
            .iter_mut()
            .find(|(ext_id, _, _)| ext_id == &slot.extension_id)
        {
            list.push(slot);
        } else {
            groups.push((
                slot.extension_id.clone(),
                slot.extension_name.clone(),
                vec![slot],
            ));
        }
    }
    groups
        .into_iter()
        .map(|(_, ext_name, list)| (ext_name, list))
        .collect()
}

/// Renders one reusable inline hotkey slot card with capture, conflict, OS failure, and reset controls.
pub(crate) fn render_hotkey_slot_card(
    slot: HotkeySlotInfo,
    os_error: Option<String>,
    is_capturing: bool,
    id_prefix: &'static str,
    idx: usize,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let theme = cx.theme();
    let tokens = design_tokens(cx);
    let fg = theme.foreground;
    let muted = theme.muted_foreground;
    let accent = theme.primary;
    let danger = theme.danger;

    let card_id = SharedString::from(format!("{id_prefix}-card-{idx}"));
    let label_id = SharedString::from(format!("{id_prefix}-label-{idx}"));
    let meta_id = SharedString::from(format!("{id_prefix}-meta-{idx}"));
    let status_badge_id = SharedString::from(format!("{id_prefix}-status-{idx}"));
    let retry_id = SharedString::from(format!("{id_prefix}-retry-{idx}"));
    let edit_id = SharedString::from(format!("{id_prefix}-edit-{idx}"));
    let reset_id = SharedString::from(format!("{id_prefix}-reset-{idx}"));

    let card = if is_capturing {
        outlined_card(cx).id(card_id).content_style(
            StyleRefinement::default()
                .rounded(px(tokens.card_radius))
                .shadow_none()
                .p(px(tokens.card_padding))
                .gap(px(tokens.card_gap))
                .border_color(accent),
        )
    } else {
        surface_card(cx).id(card_id)
    };

    let enabled = slot.extension_enabled;
    let is_modified = slot.current != slot.default;
    let id_for_capture = slot.id.clone();
    let id_for_reset = slot.id.clone();
    let id_for_retry = slot.id.clone();
    let default_display = slot.default.display();
    let has_os_error = enabled && !is_capturing && os_error.is_some();

    // Render at most one concise status badge per slot to keep the row clean and scannable.
    let status_pill: Option<AnyElement> = if !enabled {
        let text = match slot.conflict_with {
            Some(owner) => format!("已停用 · 启用后与「{owner}」冲突"),
            None => "已停用".to_owned(),
        };
        Some(
            div()
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .rounded(px(tokens.chip_radius))
                .bg(theme.muted.opacity(0.65))
                .border_1()
                .border_color(theme.border)
                .child(
                    Label::new(text)
                        .id(status_badge_id)
                        .text_xs()
                        .text_color(muted),
                )
                .into_any_element(),
        )
    } else if let Some(owner) = slot.conflict_with {
        Some(
            div()
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .rounded(px(tokens.chip_radius))
                .bg(danger.opacity(0.12))
                .border_1()
                .border_color(danger.opacity(0.32))
                .child(
                    Label::new(format!("与「{owner}」冲突"))
                        .id(status_badge_id)
                        .text_xs()
                        .text_color(danger),
                )
                .into_any_element(),
        )
    } else if has_os_error {
        Some(
            div()
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .rounded(px(tokens.chip_radius))
                .bg(danger.opacity(0.12))
                .border_1()
                .border_color(danger.opacity(0.32))
                .child(
                    Label::new("已被占用")
                        .id(status_badge_id)
                        .text_xs()
                        .text_color(danger),
                )
                .into_any_element(),
        )
    } else {
        None
    };

    let key_badge = if is_capturing {
        status_badge("按下新键（Esc 取消）", cx).into_any_element()
    } else {
        div()
            .when(!enabled, |el| el.opacity(0.6))
            .child(kbd(slot.current.display()))
            .into_any_element()
    };

    let action_btn = if is_capturing {
        secondary_button(edit_id, "取消", cx)
            .small()
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.cancel_hotkey_capture(cx) {
                    this.set_feedback("已取消快捷键修改", false);
                }
                cx.notify();
            }))
            .into_any_element()
    } else {
        tonal_button(edit_id, "修改", cx)
            .small()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.begin_hotkey_capture(id_for_capture.clone(), window, cx);
            }))
            .into_any_element()
    };

    card.child(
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
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new(slot.label)
                                    .id(label_id)
                                    .text_sm()
                                    .text_color(if enabled { fg } else { muted }),
                            )
                            .when_some(status_pill, |el, pill| el.child(pill)),
                    )
                    .child(
                        Label::new(format!("默认：{default_display}"))
                            .id(meta_id)
                            .text_xs()
                            .text_color(muted),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(key_badge)
                    .when(has_os_error, |el| {
                        el.child(
                            tonal_button(retry_id, "重试", cx)
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.retry_hotkey(&id_for_retry, cx);
                                })),
                        )
                    })
                    .when(!is_capturing && is_modified, |el| {
                        el.child(
                            ghost_button(reset_id, "默认", cx)
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reset_hotkey(&id_for_reset, cx);
                                })),
                        )
                    })
                    .child(action_btn),
            ),
    )
    .into_any_element()
}
