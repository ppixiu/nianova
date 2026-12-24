//! Optional GPUI settings panel owned by `official.preview`.

use gpui_kit::component::{ActiveTheme as _, Disableable as _, StyledExt as _, label::Label};
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use nianova_ui_sdk::design::{chip, secondary_button, separator, setting_row, tonal_button};
use nianova_ui_sdk::{ExtensionUiContext, SettingsPanelFactory};

use crate::{
    DEFAULT_MAX_IMAGE_MB, DEFAULT_MAX_TEXT_KB, EXT_PREVIEW_ID, MAX_MAX_IMAGE_MB, MAX_MAX_TEXT_KB,
    MIN_MAX_IMAGE_MB, MIN_MAX_TEXT_KB, SETTING_MAX_IMAGE_MB, SETTING_MAX_TEXT_KB,
};

const TEXT_KB_PRESETS: &[u64] = &[32, 128, 256, 512, 1024];
const TEXT_KB_STEP: u64 = 16;
const IMAGE_MB_PRESETS: &[u64] = &[5, 20, 50, 100];
const IMAGE_MB_STEP: u64 = 5;

/// Plugin-owned settings panel for built-in text/code/Markdown/image preview limits.
#[derive(Default)]
pub struct PreviewSettingsPanel;

impl PreviewSettingsPanel {
    pub fn new() -> Self {
        Self
    }
}

fn save_setting(ctx: &ExtensionUiContext, key: &str, value: serde_json::Value, cx: &mut App) {
    if let Err(err) = ctx.storage.set_setting_json(key, value) {
        if let Some(notifier) = &ctx.notifier {
            notifier.notify(&format!("保存预览设置失败：{err}"));
        }
        return;
    }
    ctx.notify_settings_changed(cx);
    cx.refresh_windows();
}

#[allow(clippy::too_many_arguments)]
fn render_numeric_limit_control(
    id_prefix: &'static str,
    setting_key: &'static str,
    value: u64,
    min: u64,
    max: u64,
    step: u64,
    unit: &'static str,
    presets: &[u64],
    ctx: &ExtensionUiContext,
    cx: &App,
) -> AnyElement {
    let fg = cx.theme().foreground;
    let mut preset_row = div().flex().items_center().gap_1p5();
    for &preset in presets {
        let ctx_c = ctx.clone();
        preset_row = preset_row.child(
            div()
                .id(SharedString::from(format!("{id_prefix}-preset-{preset}")))
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    save_setting(&ctx_c, setting_key, serde_json::json!(preset), cx);
                })
                .child(chip(format!("{preset}"), value == preset, cx)),
        );
    }

    let ctx_dec = ctx.clone();
    let ctx_inc = ctx.clone();
    div()
        .flex()
        .items_center()
        .gap_3()
        .child(preset_row)
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    secondary_button(format!("{id_prefix}-dec"), "−", cx)
                        .disabled(value <= min)
                        .on_click(move |_, _, cx| {
                            let next = value.saturating_sub(step).max(min);
                            save_setting(&ctx_dec, setting_key, serde_json::json!(next), cx);
                        }),
                )
                .child(
                    Label::new(format!("{value} {unit}"))
                        .id(SharedString::from(format!("{id_prefix}-value")))
                        .min_w(px(64.0))
                        .text_sm()
                        .font_medium()
                        .text_center()
                        .text_color(fg),
                )
                .child(
                    tonal_button(format!("{id_prefix}-inc"), "+", cx)
                        .disabled(value >= max)
                        .on_click(move |_, _, cx| {
                            let next = value.saturating_add(step).min(max);
                            save_setting(&ctx_inc, setting_key, serde_json::json!(next), cx);
                        }),
                ),
        )
        .into_any_element()
}

impl SettingsPanelFactory for PreviewSettingsPanel {
    fn extension_id(&self) -> &str {
        EXT_PREVIEW_ID
    }

    fn render_panel(
        &self,
        ctx: &ExtensionUiContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let max_text_kb = ctx
            .storage
            .get_setting_json(SETTING_MAX_TEXT_KB)
            .ok()
            .flatten()
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(MIN_MAX_TEXT_KB, MAX_MAX_TEXT_KB) as u64)
            .unwrap_or(DEFAULT_MAX_TEXT_KB);
        let max_image_mb = ctx
            .storage
            .get_setting_json(SETTING_MAX_IMAGE_MB)
            .ok()
            .flatten()
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(MIN_MAX_IMAGE_MB, MAX_MAX_IMAGE_MB) as u64)
            .unwrap_or(DEFAULT_MAX_IMAGE_MB);

        let text_control = render_numeric_limit_control(
            "preview-max-text-kb",
            SETTING_MAX_TEXT_KB,
            max_text_kb,
            MIN_MAX_TEXT_KB as u64,
            MAX_MAX_TEXT_KB as u64,
            TEXT_KB_STEP,
            "KB",
            TEXT_KB_PRESETS,
            ctx,
            cx,
        );
        let image_control = render_numeric_limit_control(
            "preview-max-image-mb",
            SETTING_MAX_IMAGE_MB,
            max_image_mb,
            MIN_MAX_IMAGE_MB as u64,
            MAX_MAX_IMAGE_MB as u64,
            IMAGE_MB_STEP,
            "MB",
            IMAGE_MB_PRESETS,
            ctx,
            cx,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(setting_row(
                "preview-setting-max-text-kb",
                "文本读取上限 (KB)",
                Some(SharedString::from(
                    "纯文本、代码与 Markdown 预览的最大单次读取字节数（16–1024 KB）",
                )),
                text_control,
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "preview-setting-max-image-mb",
                "图片预览上限 (MB)",
                Some(SharedString::from(
                    "超过此体积的图片仅展示元信息，无缩略图时仅对 ≤ 1 MB 图片回退原图预览",
                )),
                image_control,
                cx,
            ))
            .into_any_element()
    }
}
