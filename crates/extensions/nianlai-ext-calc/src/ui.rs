//! Optional GPUI settings panel owned by `official.calc`.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, StyledExt as _, label::Label, switch::Switch,
};
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use nianlai_ui_sdk::design::{chip, secondary_button, separator, setting_row, tonal_button};
use nianlai_ui_sdk::{ExtensionUiContext, SettingsPanelFactory};

use crate::{
    DEFAULT_PRECISION, EXT_CALC_ID, MAX_PRECISION, MIN_PRECISION, SETTING_PRECISION_KEY,
    SETTING_THOUSANDS_SEP_KEY,
};

const PRECISION_PRESETS: &[u32] = &[2, 6, 10, 18];

/// Plugin-owned settings panel for the built-in decimal calculator.
#[derive(Default)]
pub struct CalcSettingsPanel;

impl CalcSettingsPanel {
    pub fn new() -> Self {
        Self
    }
}

fn save_setting(ctx: &ExtensionUiContext, key: &str, value: serde_json::Value, cx: &mut App) {
    if let Err(err) = ctx.storage.set_setting_json(key, value) {
        if let Some(notifier) = &ctx.notifier {
            notifier.notify(&format!("保存计算器设置失败：{err}"));
        }
        return;
    }
    ctx.notify_settings_changed(cx);
    cx.refresh_windows();
}

impl SettingsPanelFactory for CalcSettingsPanel {
    fn extension_id(&self) -> &str {
        EXT_CALC_ID
    }

    fn render_panel(
        &self,
        ctx: &ExtensionUiContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let precision = ctx
            .storage
            .get_setting_json(SETTING_PRECISION_KEY)
            .ok()
            .flatten()
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(MIN_PRECISION, MAX_PRECISION) as u32)
            .unwrap_or(DEFAULT_PRECISION);
        let thousands_sep = ctx
            .storage
            .get_setting_json(SETTING_THOUSANDS_SEP_KEY)
            .ok()
            .flatten()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let min_p = MIN_PRECISION as u32;
        let max_p = MAX_PRECISION as u32;
        let fg = cx.theme().foreground;

        let mut presets = div().flex().items_center().gap_1p5();
        for &preset in PRECISION_PRESETS {
            let ctx_c = ctx.clone();
            presets = presets.child(
                div()
                    .id(SharedString::from(format!("calc-precision-preset-{preset}")))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        save_setting(&ctx_c, SETTING_PRECISION_KEY, serde_json::json!(preset), cx);
                    })
                    .child(chip(format!("{preset}"), precision == preset, cx)),
            );
        }

        let ctx_dec = ctx.clone();
        let ctx_inc = ctx.clone();
        let precision_control = div()
            .flex()
            .items_center()
            .gap_3()
            .child(presets)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        secondary_button("calc-precision-dec", "−", cx)
                            .disabled(precision <= min_p)
                            .on_click(move |_, _, cx| {
                                let next = precision.saturating_sub(1).max(min_p);
                                save_setting(
                                    &ctx_dec,
                                    SETTING_PRECISION_KEY,
                                    serde_json::json!(next),
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Label::new(format!("{precision} 位"))
                            .id("calc-precision-value")
                            .min_w(px(48.0))
                            .text_sm()
                            .font_medium()
                            .text_center()
                            .text_color(fg),
                    )
                    .child(
                        tonal_button("calc-precision-inc", "+", cx)
                            .disabled(precision >= max_p)
                            .on_click(move |_, _, cx| {
                                let next = precision.saturating_add(1).min(max_p);
                                save_setting(
                                    &ctx_inc,
                                    SETTING_PRECISION_KEY,
                                    serde_json::json!(next),
                                    cx,
                                );
                            }),
                    ),
            );

        let ctx_sep = ctx.clone();
        let sep_control = Switch::new("calc-thousands-sep-switch")
            .checked(thousands_sep)
            .on_change(move |checked: &bool, _, cx| {
                save_setting(
                    &ctx_sep,
                    SETTING_THOUSANDS_SEP_KEY,
                    serde_json::json!(*checked),
                    cx,
                );
            });

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(setting_row(
                "calc-setting-precision",
                "小数精度",
                Some(SharedString::from(
                    "结果保留的最多小数位数（0–18，自动去除末尾 0）",
                )),
                precision_control,
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "calc-setting-thousands-sep",
                "千分位分隔符",
                Some(SharedString::from(
                    "在结果标题中显示千分位逗号；Enter 复制始终为纯数字",
                )),
                sep_control,
                cx,
            ))
            .into_any_element()
    }
}
