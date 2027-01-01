//! Optional GPUI settings panel owned by `official.web-search`.

use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, StyledExt as _,
    input::{Input, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Entity, IntoElement as _,
    ParentElement as _, Styled as _, Window, div,
};
use nianova_ui_sdk::design::{
    chip, danger_button, ghost_button, outlined_card, primary_button, secondary_button,
    section_header, separator, setting_row, tonal_button,
};
use nianova_ui_sdk::{ExtensionUiContext, SettingsPanelFactory};
use parking_lot::Mutex;

use crate::{BrowserMode, EXT_WEB_SEARCH_ID, WebSearchService, is_http_url};

struct PanelInputs {
    window: AnyWindowHandle,
    custom_browser: Entity<InputState>,
    prefix: Entity<InputState>,
    name: Entity<InputState>,
    template: Entity<InputState>,
}

/// Plugin-owned settings panel for browser selection and web search presets.
pub struct WebSearchSettingsPanel {
    service: Arc<WebSearchService>,
    inputs: Mutex<Option<PanelInputs>>,
}

impl WebSearchSettingsPanel {
    pub fn new(service: Arc<WebSearchService>) -> Self {
        Self {
            service,
            inputs: Mutex::new(None),
        }
    }

    fn inputs_for(
        &self,
        window: &mut Window,
        cx: &mut App,
        current_custom: &str,
    ) -> (
        Entity<InputState>,
        Entity<InputState>,
        Entity<InputState>,
        Entity<InputState>,
    ) {
        let win_handle = window.window_handle();
        let mut guard = self.inputs.lock();
        let recreate = guard.as_ref().is_none_or(|p| p.window != win_handle);
        if recreate {
            let custom_browser = cx.new(|cx| {
                InputState::new(window, cx).placeholder(
                    "自定义浏览器 .exe 完整路径，如 C:\\Program Files\\...\\chrome.exe",
                )
            });
            if !current_custom.is_empty() {
                let initial = current_custom.to_owned();
                custom_browser.update(cx, |s, cx| s.set_value(initial, window, cx));
            }
            let prefix =
                cx.new(|cx| InputState::new(window, cx).placeholder("前缀，如 so（仅限字母数字）"));
            let name = cx.new(|cx| InputState::new(window, cx).placeholder("名称，如 搜狗"));
            let template = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("URL 模板，含 {query}，如 https://example.com/s?q={query}")
            });
            *guard = Some(PanelInputs {
                window: win_handle,
                custom_browser: custom_browser.clone(),
                prefix: prefix.clone(),
                name: name.clone(),
                template: template.clone(),
            });
            return (custom_browser, prefix, name, template);
        }
        let p = guard.as_ref().unwrap();
        (
            p.custom_browser.clone(),
            p.prefix.clone(),
            p.name.clone(),
            p.template.clone(),
        )
    }
}

fn save_and_refresh(
    ctx: &ExtensionUiContext,
    result: nianova_ext_sdk::Result<()>,
    cx: &mut App,
) -> bool {
    match result {
        Ok(()) => {
            ctx.notify_settings_changed(cx);
            cx.refresh_windows();
            true
        }
        Err(err) => {
            if let Some(notifier) = &ctx.notifier {
                notifier.notify(&format!("保存网页搜索设置失败：{err}"));
            }
            false
        }
    }
}

impl SettingsPanelFactory for WebSearchSettingsPanel {
    fn extension_id(&self) -> &str {
        EXT_WEB_SEARCH_ID
    }

    fn render_panel(
        &self,
        ctx: &ExtensionUiContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let cfg = self.service.config();
        let current_custom = match &cfg.browser {
            BrowserMode::Custom { path } => path.clone(),
            _ => String::new(),
        };
        let (custom_input, prefix_input, name_input, template_input) =
            self.inputs_for(window, cx, &current_custom);

        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;

        // ── Browser section ──────────────────────────────────────────────────
        let ctx_sys = ctx.clone();
        let svc_sys = Arc::clone(&self.service);
        let sys_default_btn =
            secondary_button("web-search-browser-system", "使用系统默认浏览器", cx).on_click(
                move |_, _, cx| {
                    save_and_refresh(
                        &ctx_sys,
                        svc_sys.set_browser(BrowserMode::SystemDefault, ctx_sys.storage.as_ref()),
                        cx,
                    );
                },
            );

        let mut browser_col = div().flex().flex_col().gap_2().child(setting_row(
            "web-search-system-default-row",
            "跟随系统默认浏览器",
            Some("未指定专用浏览器时，通过 Windows 默认浏览器打开链接".into()),
            div()
                .flex()
                .items_center()
                .gap_2()
                .when(cfg.browser == BrowserMode::SystemDefault, |el| {
                    el.child(chip("当前使用", true, cx))
                })
                .child(sys_default_btn),
            cx,
        ));

        let detected = self.service.browsers();
        for (idx, browser) in detected.iter().enumerate() {
            let path = browser.executable.clone();
            let path_for_click = path.clone();
            let mode = BrowserMode::Installed { path: path.clone() };
            let selected = cfg.browser == mode;
            let ctx_b = ctx.clone();
            let svc_b = Arc::clone(&self.service);
            let btn = if selected {
                tonal_button(("web-search-pick-browser", idx), "已选用", cx)
            } else {
                secondary_button(("web-search-pick-browser", idx), "选用此浏览器", cx)
            }
            .on_click(move |_, _, cx| {
                save_and_refresh(
                    &ctx_b,
                    svc_b.set_browser(
                        BrowserMode::Installed {
                            path: path_for_click.clone(),
                        },
                        ctx_b.storage.as_ref(),
                    ),
                    cx,
                );
            });
            browser_col = browser_col.child(setting_row(
                ("web-search-browser-row", idx),
                browser.name.clone(),
                Some(path.into()),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(selected, |el| el.child(chip("当前使用", true, cx)))
                    .child(btn),
                cx,
            ));
        }

        if detected.is_empty() {
            browser_col =
                browser_col.child(div().text_sm().text_color(muted).child(
                    "暂未从系统探测到已安装浏览器，可点击刷新或在下方输入自定义 .exe 路径。",
                ));
        }

        let svc_refresh = Arc::clone(&self.service);
        let refresh_btn = ghost_button("web-search-browser-refresh", "刷新浏览器列表", cx)
            .on_click(move |_, _, cx| {
                svc_refresh.refresh_browsers();
                cx.refresh_windows();
            });

        let ctx_custom = ctx.clone();
        let svc_custom = Arc::clone(&self.service);
        let custom_input_for_click = custom_input.clone();
        let custom_save_btn = primary_button("web-search-custom-save", "保存自定义浏览器", cx)
            .on_click(move |_, _, cx| {
                let value = custom_input_for_click.read(cx).value().trim().to_owned();
                let res = svc_custom.set_browser(
                    BrowserMode::Custom { path: value },
                    ctx_custom.storage.as_ref(),
                );
                save_and_refresh(&ctx_custom, res, cx);
            });

        browser_col = browser_col
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(refresh_btn)
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("浏览器路径需为存在的 .exe；保存后立即对新打开链接生效。"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Input::new(&custom_input)))
                    .child(custom_save_btn),
            );

        // ── Engines section ──────────────────────────────────────────────────
        let mut engines_col = div().flex().flex_col().gap_2();
        for (idx, engine) in cfg.engines.iter().enumerate() {
            let ctx_del = ctx.clone();
            let svc_del = Arc::clone(&self.service);
            let del_btn = danger_button(("web-search-engine-delete", idx), "删除", cx).on_click(
                move |_, _, cx| {
                    save_and_refresh(
                        &ctx_del,
                        svc_del.remove_engine(idx, ctx_del.storage.as_ref()),
                        cx,
                    );
                },
            );
            engines_col = engines_col.child(
                div()
                    .w_full()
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
                                    .text_sm()
                                    .font_medium()
                                    .text_color(fg)
                                    .child(format!("{}:  {}", engine.prefix, engine.name)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(engine.url_template.clone()),
                            ),
                    )
                    .child(del_btn),
            );
        }

        if cfg.engines.is_empty() {
            engines_col = engines_col.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("当前没有搜索引擎，可新增或恢复默认预设。"),
            );
        }

        let ctx_reset = ctx.clone();
        let svc_reset = Arc::clone(&self.service);
        let reset_btn = secondary_button("web-search-engines-reset", "恢复默认预设", cx).on_click(
            move |_, _, cx| {
                save_and_refresh(
                    &ctx_reset,
                    svc_reset.reset_engines(ctx_reset.storage.as_ref()),
                    cx,
                );
            },
        );

        let prefix_for_add = prefix_input.clone();
        let name_for_add = name_input.clone();
        let template_for_add = template_input.clone();
        let ctx_add = ctx.clone();
        let svc_add = Arc::clone(&self.service);
        let add_btn = primary_button("web-search-engine-add", "新增搜索引擎", cx).on_click(
            move |_, window, cx| {
                let prefix = prefix_for_add.read(cx).value().trim().to_owned();
                let name = name_for_add.read(cx).value().trim().to_owned();
                let template = template_for_add.read(cx).value().trim().to_owned();
                if !template.is_empty() && !is_http_url(&template) {
                    save_and_refresh(
                        &ctx_add,
                        Err(nianova_ext_sdk::NianovaError::InvalidInput(
                            "URL 模板必须以 http:// 或 https:// 开头".into(),
                        )),
                        cx,
                    );
                    return;
                }
                if save_and_refresh(
                    &ctx_add,
                    svc_add.add_engine(&prefix, &name, &template, ctx_add.storage.as_ref()),
                    cx,
                ) {
                    prefix_for_add.update(cx, |s, cx| s.set_value("", window, cx));
                    name_for_add.update(cx, |s, cx| s.set_value("", window, cx));
                    template_for_add.update(cx, |s, cx| s.set_value("", window, cx));
                }
            },
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(section_header("默认浏览器", cx))
            .child(
                outlined_card(cx)
                    .id("web-search-browser-card")
                    .child(browser_col),
            )
            .child(separator())
            .child(section_header("搜索引擎", cx))
            .child(
                outlined_card(cx).id("web-search-engines-card").child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(engines_col)
                        .child(div().flex().justify_end().child(reset_btn)),
                ),
            )
            .child(
                outlined_card(cx).id("web-search-engine-add-card").child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_medium()
                                .text_color(fg)
                                .child("新增搜索引擎"),
                        )
                        .child(Input::new(&prefix_input))
                        .child(Input::new(&name_input))
                        .child(Input::new(&template_input))
                        .child(div().flex().justify_end().child(add_btn)),
                ),
            )
            .into_any_element()
    }
}
