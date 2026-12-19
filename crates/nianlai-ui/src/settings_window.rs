//! Standalone 6-tab settings window coexisting with the search window.

use std::collections::{HashMap, HashSet};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _,
    input::{Input, InputState},
    label::Label,
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianlai_core::{
    CoreEvent, DEFAULT_FONT_SIZE, DEFAULT_UI_SCALE_PERCENT, MAX_FONT_SIZE, MAX_UI_SCALE_PERCENT,
    MIN_FONT_SIZE, MIN_UI_SCALE_PERCENT, ThemeId,
};
use nianlai_ext_sdk::{HotkeySpec, SettingField, SettingFieldKind};
use nianlai_index::{
    ExclusionConfig, ExclusionRule, ExclusionRuleKind, IndexMode, VolumeBackendStatusDto,
    preset_rule_packs,
};
use serde_json::{Value, json};

use crate::assets::{nianlai_icon_source, nianlai_mascot_source, theme_preview_colors};
use crate::design::{
    m3_chip, m3_empty_state, m3_filled_pill_button, m3_kbd, m3_outlined_button, m3_outlined_card,
    m3_section_header, m3_separator, m3_status_badge, m3_surface_card, m3_text_button,
    m3_tonal_button,
};
use crate::format::{
    exclusion_rule_kind_label, format_bytes, is_valid_global_hotkey, keystroke_to_hotkey_spec,
    truncate_middle_path,
};
use crate::runtime::{SettingsTab, UiController, load_exclusion_config};

pub(crate) const SYSTEM_FONT_LABEL: &str = "跟随系统默认";
const PREFERRED_FONTS: &[&str] = &[
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "PingFang SC",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "HarmonyOS Sans SC",
    "MiSans",
    "Segoe UI",
];

pub(crate) fn build_font_options(installed: Vec<String>) -> Vec<SharedString> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(SYSTEM_FONT_LABEL.to_lowercase());

    for raw in installed {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('.') {
            continue;
        }
        let key = trimmed.to_lowercase();
        if seen.insert(key) {
            unique.push(trimmed.to_owned());
        }
    }

    let mut options = Vec::with_capacity(unique.len() + 1);
    options.push(SharedString::from(SYSTEM_FONT_LABEL));

    let mut used = vec![false; unique.len()];
    for &preferred in PREFERRED_FONTS {
        let pref_key = preferred.to_lowercase();
        if let Some((idx, name)) = unique
            .iter()
            .enumerate()
            .find(|(i, n)| !used[*i] && n.to_lowercase() == pref_key)
        {
            used[idx] = true;
            options.push(SharedString::from(name.clone()));
        }
    }

    let mut rest: Vec<String> = unique
        .into_iter()
        .enumerate()
        .filter_map(|(i, n)| (!used[i]).then_some(n))
        .collect();
    rest.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
    options.extend(rest.into_iter().map(SharedString::from));
    options
}

/// Standard desktop settings window with 6 navigation sections.
pub struct SettingsView {
    controller: UiController,
    active_tab: SettingsTab,
    window_focus: FocusHandle,
    // General typography state
    font_select: Entity<SelectState<SearchableVec<SharedString>>>,
    // Indexing draft state
    draft_roots: Vec<String>,
    root_input: Entity<InputState>,
    preset_pack_names: Vec<String>,
    draft_exclusions: ExclusionConfig,
    new_rule_kind: ExclusionRuleKind,
    new_rule_input: Entity<InputState>,
    max_size_mb_input: Entity<InputState>,
    next_rule_seq: u64,
    // Hotkey capture state
    capturing_hotkey_id: Option<String>,
    // Extension declarative setting caches
    ext_setting_values: HashMap<(String, String), Value>,
    ext_inputs: HashMap<(String, String), Entity<InputState>>,
    // Feedback line (message, is_error)
    feedback: Option<(String, bool)>,
    _subscriptions: Vec<Subscription>,
}

fn collect_preset_pack_names() -> Vec<String> {
    let mut names = Vec::new();
    for rule in preset_rule_packs() {
        if let Some(pack) = rule.source_pack
            && !names.contains(&pack)
        {
            names.push(pack);
        }
    }
    names
}

impl SettingsView {
    pub fn new(
        controller: UiController,
        initial_tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft_roots = controller.services().settings.read().index_roots.clone();
        let draft_exclusions = {
            let settings = controller.services().settings.read();
            load_exclusion_config(controller.services().storage.as_ref(), &settings)
        };
        let preset_pack_names = collect_preset_pack_names();
        let max_size_str = draft_exclusions
            .max_file_size_bytes
            .map(|b| (b / (1024 * 1024)).max(1).to_string())
            .unwrap_or_default();

        let root_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("例如：D:\\Work 或 C:\\Users\\..."));
        let new_rule_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("目录路径、通配符或扩展名（如 *.log）"));
        let max_size_mb_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("留空表示不限制");
            if !max_size_str.is_empty() {
                st.set_value(max_size_str, window, cx);
            }
            st
        });

        let window_focus = cx.focus_handle();

        let font_options = build_font_options(cx.text_system().all_font_names());
        let saved_font_family = controller.services().settings.read().font_family.clone();
        let selected_font_idx = saved_font_family
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|target| {
                let target_key = target.to_lowercase();
                font_options
                    .iter()
                    .position(|opt| opt.to_lowercase() == target_key)
            })
            .unwrap_or(0);
        let font_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(font_options),
                Some(IndexPath::default().row(selected_font_idx)),
                window,
                cx,
            )
            .searchable(true)
        });

        let font_sub = cx.subscribe(
            &font_select,
            |this, _, ev: &SelectEvent<SearchableVec<SharedString>>, cx| {
                let SelectEvent::Confirm(value) = ev;
                let next_family = value
                    .as_ref()
                    .map(|v| v.as_ref())
                    .filter(|s| *s != SYSTEM_FONT_LABEL && !s.trim().is_empty())
                    .map(str::to_owned);
                let (font_size, ui_scale_percent) = {
                    let s = this.controller.services().settings.read();
                    (s.font_size, s.ui_scale_percent)
                };
                match this
                    .controller
                    .set_typography(next_family.clone(), font_size, ui_scale_percent, cx)
                {
                    Ok(()) => {
                        let label = next_family.as_deref().unwrap_or(SYSTEM_FONT_LABEL);
                        this.set_feedback(format!("界面字体已切换为：{label}"), false);
                    }
                    Err(err) => this.set_feedback(err.to_string(), true),
                }
                cx.notify();
            },
        );

        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.capturing_hotkey_id.is_some() {
                this.cancel_hotkey_capture();
                this.set_feedback("窗口失焦，已取消快捷键录制并恢复原键位", false);
                cx.notify();
            }
        });

        let mut view = Self {
            controller,
            active_tab: initial_tab,
            window_focus,
            font_select,
            draft_roots,
            root_input,
            preset_pack_names,
            draft_exclusions,
            new_rule_kind: ExclusionRuleKind::GlobPattern,
            new_rule_input,
            max_size_mb_input,
            next_rule_seq: 1,
            capturing_hotkey_id: None,
            ext_setting_values: HashMap::new(),
            ext_inputs: HashMap::new(),
            feedback: None,
            _subscriptions: vec![font_sub, activation_sub],
        };
        if initial_tab == SettingsTab::Modules {
            view.load_ext_settings();
        }
        view
    }

    fn cancel_hotkey_capture(&mut self) {
        self.capturing_hotkey_id = None;
        self.controller.end_hotkey_capture();
    }

    pub fn set_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.active_tab = tab;
        self.cancel_hotkey_capture();
        self.feedback = None;
        if tab == SettingsTab::Modules {
            self.load_ext_settings();
        }
        cx.notify();
    }

    /// Triggers a repaint so live index statistics update immediately.
    pub fn refresh_index_status(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    fn set_feedback(&mut self, msg: impl Into<String>, is_error: bool) {
        self.feedback = Some((msg.into(), is_error));
    }

    fn load_ext_settings(&mut self) {
        let services = self.controller.services();
        let (statuses, schemas) = {
            let mgr = services.ext_manager.read();
            let map: HashMap<String, Vec<SettingField>> =
                mgr.settings_schemas().into_iter().collect();
            (mgr.list_statuses(), map)
        };

        self.ext_setting_values.clear();
        let mut first_error = None;
        for status in statuses {
            if !status.enabled {
                continue;
            }
            let ext_id = &status.manifest.id;
            let Some(fields) = schemas.get(ext_id) else {
                continue;
            };
            if fields.is_empty() {
                continue;
            }
            match services.storage.for_extension(ext_id) {
                Ok(store) => {
                    for field in fields {
                        match store.get_setting_json(&field.key) {
                            Ok(Some(val)) => {
                                self.ext_setting_values
                                    .insert((ext_id.clone(), field.key.clone()), val);
                            }
                            Ok(None) => {}
                            Err(err) => {
                                if first_error.is_none() {
                                    first_error = Some(format!(
                                        "读取扩展「{}」设置失败：{err}",
                                        status.manifest.display_name
                                    ));
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(format!(
                            "无法打开扩展「{}」存储：{err}",
                            status.manifest.display_name
                        ));
                    }
                }
            }
        }
        if let Some(msg) = first_error {
            self.set_feedback(msg, true);
        }
    }

    fn save_ext_setting(
        &mut self,
        ext_id: &str,
        key: &str,
        value: Value,
        success_msg: Option<&str>,
    ) {
        let services = self.controller.services();
        match services.storage.for_extension(ext_id) {
            Ok(store) => match store.set_setting_json(key, value.clone()) {
                Ok(()) => {
                    self.ext_setting_values
                        .insert((ext_id.to_owned(), key.to_owned()), value);
                    services.events.publish(&CoreEvent::SettingsChanged);
                    if let Some(msg) = success_msg {
                        self.set_feedback(msg, false);
                    }
                }
                Err(err) => self.set_feedback(err.to_string(), true),
            },
            Err(err) => self.set_feedback(err.to_string(), true),
        }
    }

    fn ensure_ext_input(
        &mut self,
        ext_id: &str,
        field: &SettingField,
        current_value: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let key = (ext_id.to_owned(), field.key.clone());
        if let Some(existing) = self.ext_inputs.get(&key) {
            return existing.clone();
        }
        let val = current_value.to_owned();
        let ph = placeholder.to_owned();
        let input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder(ph);
            if !val.is_empty() {
                st.set_value(val, window, cx);
            }
            st
        });
        self.ext_inputs.insert(key, input.clone());
        input
    }

    fn toggle_preset_pack(&mut self, pack_name: &str, cx: &mut Context<Self>) {
        let existing_indices: Vec<usize> = self
            .draft_exclusions
            .rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.source_pack.as_deref() == Some(pack_name))
            .map(|(i, _)| i)
            .collect();

        if existing_indices.is_empty() {
            let additions: Vec<ExclusionRule> = preset_rule_packs()
                .into_iter()
                .filter(|r| r.source_pack.as_deref() == Some(pack_name))
                .collect();
            self.draft_exclusions.rules.extend(additions);
            self.set_feedback(format!("已展开预置规则包「{pack_name}」，点击保存规则后生效"), false);
        } else {
            let all_enabled = existing_indices
                .iter()
                .all(|&i| self.draft_exclusions.rules[i].enabled);
            let target = !all_enabled;
            for i in existing_indices {
                self.draft_exclusions.rules[i].enabled = target;
            }
            let state_label = if target { "启用" } else { "停用" };
            self.set_feedback(
                format!("已{state_label}预置规则包「{pack_name}」，点击保存规则后生效"),
                false,
            );
        }
        cx.notify();
    }

    fn add_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self.new_rule_input.read(cx).value().trim().to_owned();
        if pattern.is_empty() {
            self.set_feedback("请输入有效的排除规则内容", true);
            cx.notify();
            return;
        }
        let id = format!(
            "custom.{}.{}",
            chrono::Utc::now().timestamp_millis(),
            self.next_rule_seq
        );
        self.next_rule_seq += 1;
        self.draft_exclusions.rules.push(ExclusionRule {
            id,
            kind: self.new_rule_kind,
            pattern,
            enabled: true,
            source_pack: None,
        });
        self.new_rule_input
            .update(cx, |st, cx| st.set_value("", window, cx));
        self.set_feedback("已添加规则草稿，点击“保存规则”后生效", false);
        cx.notify();
    }

    fn save_exclusions(&mut self, cx: &mut Context<Self>) {
        let raw_mb = self.max_size_mb_input.read(cx).value().trim().to_owned();
        let max_bytes = if raw_mb.is_empty() {
            None
        } else {
            match raw_mb.parse::<u64>() {
                Ok(mb) if mb > 0 => mb.checked_mul(1024 * 1024),
                _ => {
                    self.set_feedback("文件大小上限必须是正整数（MB）或留空", true);
                    cx.notify();
                    return;
                }
            }
        };
        if !raw_mb.is_empty() && max_bytes.is_none() {
            self.set_feedback("文件大小上限数值过大", true);
            cx.notify();
            return;
        }
        self.draft_exclusions.max_file_size_bytes = max_bytes;
        match self
            .controller
            .save_exclusions(self.draft_exclusions.clone(), cx)
        {
            Ok(diff) => {
                let mut parts = vec!["规则已保存".to_owned()];
                if diff.newly_excluded_count > 0 {
                    parts.push(format!("即时移除 {} 项", diff.newly_excluded_count));
                }
                if diff.needs_full_rescan {
                    parts.push("已触发后台重建索引".to_owned());
                } else if !diff.removed_dirs.is_empty() {
                    parts.push(format!("已触发 {} 个目录增量补扫", diff.removed_dirs.len()));
                }
                self.set_feedback(parts.join(" · "), false);
            }
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }

    fn save_roots(&mut self, cx: &mut Context<Self>) {
        match self
            .controller
            .save_index_roots(self.draft_roots.clone(), cx)
        {
            Ok(()) => self.set_feedback("索引目录已保存，正在后台重新扫描", false),
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }
}

impl Drop for SettingsView {
    fn drop(&mut self) {
        self.controller.end_hotkey_capture();
        self.controller.clear_settings_handle();
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let surface = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let accent = theme.primary;
        let danger = theme.danger;

        let active_tab = self.active_tab;
        let feedback = self.feedback.clone();

        let page_content: AnyElement = match active_tab {
            SettingsTab::General => self.render_general(cx).into_any_element(),
            SettingsTab::Indexing => self.render_indexing(cx).into_any_element(),
            SettingsTab::Hotkeys => self.render_hotkeys(cx).into_any_element(),
            SettingsTab::Appearance => self.render_appearance(cx).into_any_element(),
            SettingsTab::Modules => self.render_modules(window, cx).into_any_element(),
            SettingsTab::About => self.render_about(cx).into_any_element(),
        };

        div()
            .id("settings-root")
            .role(Role::Region)
            .track_focus(&self.window_focus)
            .size_full()
            .flex()
            .bg(bg)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                let Some(binding_id) = this.capturing_hotkey_id.clone() else {
                    return;
                };
                cx.stop_propagation();
                if ev.keystroke.key.eq_ignore_ascii_case("escape")
                    && !ev.keystroke.modifiers.control
                    && !ev.keystroke.modifiers.alt
                    && !ev.keystroke.modifiers.shift
                    && !ev.keystroke.modifiers.platform
                {
                    this.cancel_hotkey_capture();
                    this.set_feedback("已取消快捷键修改", false);
                    cx.notify();
                    return;
                }
                let Some(spec) = keystroke_to_hotkey_spec(&ev.keystroke) else {
                    return;
                };
                if !is_valid_global_hotkey(&spec) {
                    this.set_feedback("请包含 Ctrl / Alt / Shift / Win 修饰键，或使用 F1–F24", true);
                    cx.notify();
                    return;
                }
                let check_result = {
                    let mgr = this.controller.services().ext_manager.read();
                    let hotkeys = mgr.hotkeys();
                    let unchanged = hotkeys
                        .list()
                        .into_iter()
                        .any(|b| b.id == binding_id && b.current == spec);
                    if unchanged {
                        Ok(true)
                    } else if let Some(owner) = hotkeys.check_conflict(&binding_id, &spec) {
                        Err(owner)
                    } else {
                        Ok(false)
                    }
                };
                match check_result {
                    Ok(true) => {
                        this.cancel_hotkey_capture();
                        this.set_feedback("快捷键未变化", false);
                        cx.notify();
                        return;
                    }
                    Err(owner) => {
                        this.set_feedback(
                            format!(
                                "快捷键 {} 与「{owner}」冲突，请换一个组合键（Esc 取消）",
                                spec.display()
                            ),
                            true,
                        );
                        cx.notify();
                        return;
                    }
                    Ok(false) => {}
                }
                match this.controller.rebind_hotkey(&binding_id, spec.clone(), cx) {
                    Ok(()) => {
                        this.capturing_hotkey_id = None;
                        this.controller.end_hotkey_capture();
                        this.set_feedback(format!("快捷键已更新为 {}", spec.display()), false);
                    }
                    Err(err) => {
                        this.set_feedback(
                            format!(
                                "无法绑定 {}（可能被系统或其他软件占用）：{err}（请换一个组合键或按 Esc 取消）",
                                spec.display()
                            ),
                            true,
                        );
                    }
                }
                cx.notify();
            }))
            // Left navigation sidebar (M3 pill nav)
            .child(
                div()
                    .w(px(196.0))
                    .h_full()
                    .bg(surface)
                    .border_r_1()
                    .border_color(border)
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .px_2()
                            .pb_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                img(nianlai_icon_source())
                                    .w(px(26.0))
                                    .h(px(26.0))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                Label::new("拈来设置")
                                    .id("settings-sidebar-brand")
                                    .text_sm()
                                    .text_color(fg),
                            ),
                    )
                    .children(SettingsTab::all().iter().copied().map(|tab| {
                        let selected = tab == active_tab;
                        let item_bg = if selected {
                            accent.opacity(0.16)
                        } else {
                            surface
                        };
                        let text_color = if selected { accent } else { fg };
                        div()
                            .id(("settings-nav", tab as usize))
                            .px_3p5()
                            .py_2()
                            .rounded_full()
                            .bg(item_bg)
                            .cursor_pointer()
                            .text_sm()
                            .text_color(text_color)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_tab(tab, cx);
                            }))
                            .child(tab.label())
                    })),
            )
            // Right content area
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(bg)
                    .child(
                        div()
                            .px_6()
                            .py_4()
                            .border_b_1()
                            .border_color(border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new(active_tab.label())
                                    .id("settings-header-title")
                                    .text_lg()
                                    .text_color(fg),
                            )
                            .when_some(feedback, |el, (msg, is_error)| {
                                el.child(if is_error {
                                    div()
                                        .px_3()
                                        .py_1()
                                        .rounded_full()
                                        .bg(danger.opacity(0.12))
                                        .child(
                                            Label::new(msg)
                                                .id("settings-feedback-error")
                                                .text_xs()
                                                .text_color(danger),
                                        )
                                        .into_any_element()
                                } else {
                                    m3_status_badge(msg, cx).into_any_element()
                                })
                            }),
                    )
                    .child(
                        div()
                            .id("settings-scroll-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_6()
                            .child(page_content),
                    ),
            )
    }
}

impl SettingsView {
    fn render_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let (auto_launch, index_paused, font_family, font_size, ui_scale_percent, effective_px) = {
            let s = self.controller.services().settings.read();
            (
                s.auto_launch,
                s.index_paused,
                s.font_family.clone(),
                s.font_size,
                s.ui_scale_percent,
                s.effective_font_size_px(),
            )
        };
        let autolaunch_available = self.controller.services().autolaunch.is_some();
        let info = self.controller.services().storage.info();
        let font_size_presets = [13u16, 14, 15, 16, 18, 20];
        let ui_scale_presets = [90u16, 100, 110, 125, 140];
        let fam_dec = font_family.clone();
        let fam_inc = font_family.clone();
        let fam_scale_dec = font_family.clone();
        let fam_scale_inc = font_family.clone();
        let fam_size_preset = font_family.clone();
        let fam_scale_preset = font_family;

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                m3_surface_card()
                    .id("general-autolaunch-card")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(m3_section_header("开机自动启动", cx))
                                    .child(
                                        Label::new(if autolaunch_available {
                                            "登录系统后自动在托盘待命"
                                        } else {
                                            "当前运行环境未启用自启动后端"
                                        })
                                        .id("general-autolaunch-desc")
                                        .text_xs()
                                        .text_color(muted),
                                    ),
                            )
                            .child(
                                Switch::new("settings-autolaunch-switch")
                                    .checked(auto_launch)
                                    .disabled(!autolaunch_available)
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        match this.controller.set_auto_launch(*checked, cx) {
                                            Ok(()) => this.set_feedback("开机自启设置已更新", false),
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                m3_surface_card()
                    .id("general-pause-card")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(m3_section_header("暂停后台索引", cx))
                                    .child(
                                        Label::new("暂停后保留现有索引快照，仍可继续搜索")
                                            .id("general-pause-desc")
                                            .text_xs()
                                            .text_color(muted),
                                    ),
                            )
                            .child(
                                Switch::new("settings-pause-index-switch")
                                    .checked(index_paused)
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        match this.controller.set_index_paused(*checked, cx) {
                                            Ok(()) => this.set_feedback(
                                                if *checked {
                                                    "后台索引已暂停"
                                                } else {
                                                    "后台索引已恢复"
                                                },
                                                false,
                                            ),
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                m3_surface_card()
                    .id("general-display-card")
                    .child(m3_section_header("字体与显示缩放", cx))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                Label::new("界面字体")
                                    .id("general-font-label")
                                    .text_xs()
                                    .text_color(fg),
                            )
                            .child(
                                div().w(px(280.0)).child(
                                    Select::new(&self.font_select)
                                        .id("general-font-select")
                                        .menu_max_h(px(280.0))
                                        .search_placeholder("搜索系统字体…")
                                        .accessibility_label("界面字体"),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                Label::new("字体大小")
                                    .id("general-font-size-label")
                                    .text_xs()
                                    .text_color(fg),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        m3_outlined_button("general-font-size-dec", "-")
                                            .small()
                                            .disabled(font_size <= MIN_FONT_SIZE)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let next = font_size
                                                    .saturating_sub(1)
                                                    .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                                                match this.controller.set_typography(
                                                    fam_dec.clone(),
                                                    next,
                                                    ui_scale_percent,
                                                    cx,
                                                ) {
                                                    Ok(()) => this.set_feedback(
                                                        format!("字体大小已调整为 {next} px"),
                                                        false,
                                                    ),
                                                    Err(err) => {
                                                        this.set_feedback(err.to_string(), true)
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Label::new(format!("{font_size} px"))
                                            .id("general-font-size-value")
                                            .text_xs()
                                            .text_color(fg),
                                    )
                                    .child(
                                        m3_outlined_button("general-font-size-inc", "+")
                                            .small()
                                            .disabled(font_size >= MAX_FONT_SIZE)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let next = font_size
                                                    .saturating_add(1)
                                                    .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                                                match this.controller.set_typography(
                                                    fam_inc.clone(),
                                                    next,
                                                    ui_scale_percent,
                                                    cx,
                                                ) {
                                                    Ok(()) => this.set_feedback(
                                                        format!("字体大小已调整为 {next} px"),
                                                        false,
                                                    ),
                                                    Err(err) => {
                                                        this.set_feedback(err.to_string(), true)
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .children(font_size_presets.into_iter().enumerate().map(
                                        |(idx, preset)| {
                                            let selected = font_size == preset;
                                            let fam = fam_size_preset.clone();
                                            let btn = if selected {
                                                m3_filled_pill_button(
                                                    ("general-font-size-preset", idx),
                                                    format!("{preset}"),
                                                )
                                            } else {
                                                m3_outlined_button(
                                                    ("general-font-size-preset", idx),
                                                    format!("{preset}"),
                                                )
                                            };
                                            btn.small().on_click(cx.listener(
                                                move |this, _, _, cx| {
                                                    match this.controller.set_typography(
                                                        fam.clone(),
                                                        preset,
                                                        ui_scale_percent,
                                                        cx,
                                                    ) {
                                                        Ok(()) => this.set_feedback(
                                                            format!(
                                                                "字体大小已调整为 {preset} px"
                                                            ),
                                                            false,
                                                        ),
                                                        Err(err) => {
                                                            this.set_feedback(err.to_string(), true)
                                                        }
                                                    }
                                                    cx.notify();
                                                },
                                            ))
                                        },
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                Label::new("界面缩放")
                                    .id("general-ui-scale-label")
                                    .text_xs()
                                    .text_color(fg),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        m3_outlined_button("general-ui-scale-dec", "-")
                                            .small()
                                            .disabled(ui_scale_percent <= MIN_UI_SCALE_PERCENT)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let next = ui_scale_percent.saturating_sub(5).clamp(
                                                    MIN_UI_SCALE_PERCENT,
                                                    MAX_UI_SCALE_PERCENT,
                                                );
                                                match this.controller.set_typography(
                                                    fam_scale_dec.clone(),
                                                    font_size,
                                                    next,
                                                    cx,
                                                ) {
                                                    Ok(()) => this.set_feedback(
                                                        format!("界面缩放已调整为 {next}%"),
                                                        false,
                                                    ),
                                                    Err(err) => {
                                                        this.set_feedback(err.to_string(), true)
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Label::new(format!("{ui_scale_percent}%"))
                                            .id("general-ui-scale-value")
                                            .text_xs()
                                            .text_color(fg),
                                    )
                                    .child(
                                        m3_outlined_button("general-ui-scale-inc", "+")
                                            .small()
                                            .disabled(ui_scale_percent >= MAX_UI_SCALE_PERCENT)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let next = ui_scale_percent.saturating_add(5).clamp(
                                                    MIN_UI_SCALE_PERCENT,
                                                    MAX_UI_SCALE_PERCENT,
                                                );
                                                match this.controller.set_typography(
                                                    fam_scale_inc.clone(),
                                                    font_size,
                                                    next,
                                                    cx,
                                                ) {
                                                    Ok(()) => this.set_feedback(
                                                        format!("界面缩放已调整为 {next}%"),
                                                        false,
                                                    ),
                                                    Err(err) => {
                                                        this.set_feedback(err.to_string(), true)
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .children(ui_scale_presets.into_iter().enumerate().map(
                                        |(idx, preset)| {
                                            let selected = ui_scale_percent == preset;
                                            let fam = fam_scale_preset.clone();
                                            let btn = if selected {
                                                m3_filled_pill_button(
                                                    ("general-ui-scale-preset", idx),
                                                    format!("{preset}%"),
                                                )
                                            } else {
                                                m3_outlined_button(
                                                    ("general-ui-scale-preset", idx),
                                                    format!("{preset}%"),
                                                )
                                            };
                                            btn.small().on_click(cx.listener(
                                                move |this, _, _, cx| {
                                                    match this.controller.set_typography(
                                                        fam.clone(),
                                                        font_size,
                                                        preset,
                                                        cx,
                                                    ) {
                                                        Ok(()) => this.set_feedback(
                                                            format!("界面缩放已调整为 {preset}%"),
                                                            false,
                                                        ),
                                                        Err(err) => {
                                                            this.set_feedback(err.to_string(), true)
                                                        }
                                                    }
                                                    cx.notify();
                                                },
                                            ))
                                        },
                                    )),
                            ),
                    )
                    .child(m3_separator())
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        Label::new(format!("实际基准字号：{effective_px:.1} px"))
                                            .id("general-effective-font-size")
                                            .text_xs()
                                            .text_color(muted),
                                    )
                                    .child(
                                        Label::new("预览：信手拈来，一键即达 · Nianlai 0123456789")
                                            .id("general-typography-preview")
                                            .text_base()
                                            .text_color(fg),
                                    ),
                            )
                            .child(
                                m3_text_button("general-typography-reset", "恢复默认")
                                    .small()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        match this.controller.set_typography(
                                            None,
                                            DEFAULT_FONT_SIZE,
                                            DEFAULT_UI_SCALE_PERCENT,
                                            cx,
                                        ) {
                                            Ok(()) => {
                                                this.font_select.update(cx, |s, cx| {
                                                    s.set_selected_index(
                                                        Some(IndexPath::default().row(0)),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                                this.set_feedback(
                                                    "字体与显示缩放已恢复默认",
                                                    false,
                                                );
                                            }
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                m3_surface_card()
                    .id("general-mode-card")
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(m3_section_header("运行模式与数据位置", cx))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Label::new("当前模式：")
                                            .id("general-mode-label")
                                            .text_xs()
                                            .text_color(fg),
                                    )
                                    .child(m3_status_badge(info.mode.label(), cx)),
                            )
                            .child(
                                Label::new(format!(
                                    "数据目录：{}",
                                    truncate_middle_path(&info.root_dir.display().to_string(), 68)
                                ))
                                .id("general-data-dir-label")
                                .text_xs()
                                .text_color(muted),
                            ),
                    ),
            )
    }

    fn render_indexing(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let stats = self.controller.services().index_engine.stats();
        let volumes = self.controller.services().index_engine.volume_statuses();
        let service_version = self.controller.services().index_engine.service_version();
        let kind_options = [
            ExclusionRuleKind::Directory,
            ExclusionRuleKind::GlobPattern,
            ExclusionRuleKind::Extension,
        ];

        div()
            .flex()
            .flex_col()
            .gap_4()
            // Mode summary card
            .child(
                m3_surface_card()
                    .id("indexing-summary-card")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(m3_section_header("当前索引模式", cx))
                                    .child(
                                        Label::new(format!(
                                            "共 {} 个文件 · {} 个目录{}",
                                            stats.file_count,
                                            stats.dir_count,
                                            if stats.is_scanning { " · 扫描中…" } else { "" }
                                        ))
                                        .id("indexing-stats-label")
                                        .text_xs()
                                        .text_color(muted),
                                    )
                                    .when_some(
                                        service_version
                                            .filter(|_| stats.mode == IndexMode::ServiceConnected),
                                        |el, ver| {
                                            el.child(
                                                Label::new(format!("服务版本 v{ver}"))
                                                    .id("indexing-service-version")
                                                    .text_xs()
                                                    .text_color(muted),
                                            )
                                        },
                                    ),
                            )
                            .child(m3_status_badge(stats.mode.label(), cx)),
                    )
                    .when(!volumes.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .children(volumes.into_iter().map(|vol| match vol {
                                    VolumeBackendStatusDto::UsnMft { volume } => {
                                        m3_chip(format!("{volume} · USN/MFT"), true, cx)
                                    }
                                    VolumeBackendStatusDto::DirFallback { volume, reason } => {
                                        m3_chip(
                                            format!("{volume} · 目录回退（{reason}）"),
                                            false,
                                            cx,
                                        )
                                    }
                                })),
                        )
                    }),
            )
            // Index roots card
            .child(
                m3_surface_card()
                    .id("indexing-roots-card")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(m3_section_header("索引根目录", cx))
                            .child(
                                m3_filled_pill_button("pick-root-btn", "选择文件夹")
                                    .small()
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        let rx = cx.prompt_for_paths(PathPromptOptions {
                                            files: false,
                                            directories: true,
                                            multiple: false,
                                            prompt: Some("选择索引目录".into()),
                                        });
                                        cx.spawn(async move |weak, cx| {
                                            let Ok(Ok(Some(paths))) = rx.await else {
                                                return;
                                            };
                                            let Some(picked) = paths.into_iter().next() else {
                                                return;
                                            };
                                            let picked_str = picked.to_string_lossy().into_owned();
                                            if picked_str.trim().is_empty() {
                                                return;
                                            }
                                            let _ = weak.update(cx, |this, cx| {
                                                let duplicate = this.draft_roots.iter().any(|r| {
                                                    r.eq_ignore_ascii_case(&picked_str)
                                                });
                                                if duplicate {
                                                    this.set_feedback(
                                                        "该目录已在索引列表中",
                                                        false,
                                                    );
                                                    cx.notify();
                                                } else {
                                                    this.draft_roots.push(picked_str);
                                                    this.save_roots(cx);
                                                }
                                            });
                                        })
                                        .detach();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(self.draft_roots.iter().enumerate().map(|(idx, root)| {
                                div()
                                    .id(("root-row", idx))
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(12.0))
                                    .bg(bg)
                                    .border_1()
                                    .border_color(border)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        Label::new(truncate_middle_path(root, 64))
                                            .id(("root-path-label", idx))
                                            .text_xs()
                                            .text_color(fg),
                                    )
                                    .child(
                                        m3_text_button(("rm-root-btn", idx), "移除")
                                            .small()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if idx < this.draft_roots.len() {
                                                    this.draft_roots.remove(idx);
                                                    this.save_roots(cx);
                                                }
                                            })),
                                    )
                            }))
                            .when(self.draft_roots.is_empty(), |el| {
                                el.child(m3_empty_state(
                                    "尚未配置索引目录",
                                    "点击“选择文件夹”添加要索引的目录",
                                ))
                            }),
                    )
                    .child(m3_separator())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(Input::new(&self.root_input)))
                            .child(
                                m3_tonal_button("add-root-btn", "添加目录", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let path =
                                            this.root_input.read(cx).value().trim().to_owned();
                                        if path.is_empty() {
                                            return;
                                        }
                                        let duplicate = this
                                            .draft_roots
                                            .iter()
                                            .any(|r| r.eq_ignore_ascii_case(&path));
                                        if duplicate {
                                            this.set_feedback("该目录已在索引列表中", false);
                                            cx.notify();
                                            return;
                                        }
                                        this.draft_roots.push(path);
                                        this.root_input.update(cx, |st, cx| {
                                            st.set_value("", window, cx);
                                        });
                                        this.save_roots(cx);
                                    })),
                            ),
                    ),
            )
            // Exclusion rules card
            .child(
                m3_surface_card()
                    .id("indexing-exclusions-card")
                    .child(m3_section_header("排除规则", cx))
                    // Preset packs
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new("预置规则包：")
                                    .id("excl-presets-heading")
                                    .text_xs()
                                    .text_color(muted),
                            )
                            .children(self.preset_pack_names.iter().enumerate().map(
                                |(idx, pack)| {
                                    let pack_name = pack.clone();
                                    let matching: Vec<_> = self
                                        .draft_exclusions
                                        .rules
                                        .iter()
                                        .filter(|r| r.source_pack.as_deref() == Some(pack.as_str()))
                                        .collect();
                                    let is_on =
                                        !matching.is_empty() && matching.iter().all(|r| r.enabled);
                                    let label = if is_on {
                                        format!("{pack} · 已启用")
                                    } else {
                                        format!("{pack} · 已停用")
                                    };
                                    let btn = if is_on {
                                        m3_filled_pill_button(("preset-pack-btn", idx), label)
                                    } else {
                                        m3_outlined_button(("preset-pack-btn", idx), label)
                                    };
                                    btn.small().on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_preset_pack(&pack_name, cx);
                                    }))
                                },
                            )),
                    )
                    // Hidden/system & max file size controls
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_4()
                            .child(
                                Switch::new("excl-hidden-switch")
                                    .small()
                                    .checked(self.draft_exclusions.exclude_hidden)
                                    .label("排除隐藏文件")
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        this.draft_exclusions.exclude_hidden = *checked;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Switch::new("excl-system-switch")
                                    .small()
                                    .checked(self.draft_exclusions.exclude_system)
                                    .label("排除系统文件")
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        this.draft_exclusions.exclude_system = *checked;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Label::new("大小上限 (MB)")
                                            .id("excl-maxsize-label")
                                            .text_xs()
                                            .text_color(muted),
                                    )
                                    .child(
                                        div()
                                            .w(px(120.0))
                                            .child(Input::new(&self.max_size_mb_input)),
                                    ),
                            ),
                    )
                    .child(m3_separator())
                    // Add custom rule row
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .children(kind_options.into_iter().enumerate().map(
                                        |(idx, kind)| {
                                            let selected = self.new_rule_kind == kind;
                                            div()
                                                .id(("rule-kind-chip", idx))
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.new_rule_kind = kind;
                                                    cx.notify();
                                                }))
                                                .child(m3_chip(
                                                    exclusion_rule_kind_label(kind),
                                                    selected,
                                                    cx,
                                                ))
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.new_rule_input)),
                            )
                            .child(
                                m3_tonal_button("add-rule-btn", "添加规则", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_rule(window, cx);
                                    })),
                            ),
                    )
                    // Rule list
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .children(self.draft_exclusions.rules.iter().enumerate().map(
                                |(idx, rule)| {
                                    div()
                                        .id(("excl-rule-row", idx))
                                        .px_3()
                                        .py_1p5()
                                        .rounded(px(12.0))
                                        .bg(bg)
                                        .border_1()
                                        .border_color(border)
                                        .flex()
                                        .items_center()
                                        .gap_2p5()
                                        .child(m3_chip(
                                            exclusion_rule_kind_label(rule.kind),
                                            false,
                                            cx,
                                        ))
                                        .child(
                                            div().flex_1().min_w_0().child(
                                                Label::new(truncate_middle_path(&rule.pattern, 48))
                                                    .id(("excl-rule-pattern", idx))
                                                    .text_xs()
                                                    .text_color(fg),
                                            ),
                                        )
                                        .when_some(rule.source_pack.clone(), |el, pack| {
                                            el.child(
                                                Label::new(pack)
                                                    .id(("excl-rule-pack", idx))
                                                    .text_xs()
                                                    .text_color(muted),
                                            )
                                        })
                                        .child(
                                            Switch::new(("rule-toggle", idx))
                                                .small()
                                                .checked(rule.enabled)
                                                .on_change(cx.listener(
                                                    move |this, checked: &bool, _, cx| {
                                                        if let Some(r) =
                                                            this.draft_exclusions.rules.get_mut(idx)
                                                        {
                                                            r.enabled = *checked;
                                                            cx.notify();
                                                        }
                                                    },
                                                )),
                                        )
                                        .child(
                                            m3_text_button(("rm-rule-btn", idx), "删除")
                                                .small()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if idx < this.draft_exclusions.rules.len() {
                                                        this.draft_exclusions.rules.remove(idx);
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                },
                            )),
                    )
                    .child(
                        div()
                            .pt_1()
                            .flex()
                            .items_center()
                            .justify_end()
                            .child(
                                m3_filled_pill_button("save-rules-btn", "保存规则")
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_exclusions(cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_hotkeys(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let accent = theme.primary;

        let bindings = self.controller.services().ext_manager.read().hotkeys().list();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                Label::new("点击“修改”后直接按下新的组合键；录制时会暂时释放本应用已绑定的快捷键以检测冲突。若被其他软件或系统占用，请先释放或更换组合键。")
                    .id("hotkeys-intro-label")
                    .text_xs()
                    .text_color(muted),
            )
            .when(bindings.is_empty(), |el| {
                el.child(m3_empty_state(
                    "暂无全局快捷键",
                    "当前没有已注册的全局快捷键",
                ))
            })
            .children(bindings.into_iter().enumerate().map(|(idx, binding)| {
                let is_capturing = self.capturing_hotkey_id.as_deref() == Some(&binding.id);
                let id_for_capture = binding.id.clone();
                let card = if is_capturing {
                    m3_outlined_card()
                        .id(("hotkey-card", idx))
                        .content_style(
                            StyleRefinement::default()
                                .rounded(px(16.0))
                                .shadow_none()
                                .border_color(accent),
                        )
                } else {
                    m3_surface_card().id(("hotkey-card", idx))
                };
                let key_badge = if is_capturing {
                    m3_status_badge("请按下新快捷键（Esc 取消）", cx).into_any_element()
                } else {
                    m3_kbd(binding.current.display()).into_any_element()
                };
                let btn = if is_capturing {
                    m3_outlined_button(("rebind-btn", idx), "取消")
                } else {
                    m3_tonal_button(("rebind-btn", idx), "修改", cx)
                };

                card.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .min_w_0()
                                .child(
                                    Label::new(binding.label)
                                        .id(("hotkey-label", idx))
                                        .text_sm()
                                        .text_color(theme.foreground),
                                )
                                .child(
                                    Label::new(format!(
                                        "来源：{} · 默认：{}",
                                        binding.extension_id,
                                        binding.default.display()
                                    ))
                                    .id(("hotkey-meta", idx))
                                    .text_xs()
                                    .text_color(muted),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(key_badge)
                                .child(btn.small().on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if is_capturing {
                                            this.cancel_hotkey_capture();
                                            this.set_feedback("已取消快捷键修改", false);
                                        } else {
                                            this.controller.begin_hotkey_capture();
                                            this.capturing_hotkey_id = Some(id_for_capture.clone());
                                            this.window_focus.focus(window, cx);
                                        }
                                        cx.notify();
                                    },
                                ))),
                        ),
                )
            }))
    }

    fn render_appearance(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let surface = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.primary;

        let active_theme = self.controller.services().settings.read().theme;

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                m3_surface_card()
                    .id("appearance-intro-card")
                    .child(
                        Label::new(
                            "所有 6 套 Material 3 主题共用同一套静态品牌图标（猫耳放大镜），仅切换界面配色。",
                        )
                        .id("appearance-intro-label")
                        .text_xs()
                        .text_color(muted),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .children(ThemeId::all().iter().copied().enumerate().map(|(idx, id)| {
                        let selected = id == active_theme;
                        let (sw_bg, sw_primary, sw_secondary) = theme_preview_colors(id);
                        let name_label = if id == ThemeId::Teal {
                            format!("{}（默认）", id.display_name())
                        } else {
                            id.display_name().to_owned()
                        };
                        div()
                            .id(("theme-card", idx))
                            .w(px(206.0))
                            .p_3()
                            .rounded(px(16.0))
                            .bg(surface)
                            .border_2()
                            .border_color(if selected { accent } else { border })
                            .cursor_pointer()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                match this.controller.set_theme(id, cx) {
                                    Ok(()) => this.set_feedback(
                                        format!("已切换主题：{}", id.display_name()),
                                        false,
                                    ),
                                    Err(err) => this.set_feedback(err.to_string(), true),
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .h(px(54.0))
                                    .rounded(px(10.0))
                                    .bg(sw_bg)
                                    .border_1()
                                    .border_color(border)
                                    .p_2()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().w(px(26.0)).h(px(26.0)).rounded_full().bg(sw_primary))
                                    .child(
                                        div()
                                            .flex_1()
                                            .h(px(14.0))
                                            .rounded(px(6.0))
                                            .bg(sw_secondary),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        Label::new(name_label)
                                            .id(("theme-name-label", idx))
                                            .text_sm()
                                            .text_color(fg),
                                    )
                                    .when(selected, |el| el.child(m3_status_badge("当前", cx))),
                            )
                    })),
            )
    }

    fn render_modules(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;

        let (statuses, schemas) = {
            let mgr = self.controller.services().ext_manager.read();
            let map: HashMap<String, Vec<SettingField>> =
                mgr.settings_schemas().into_iter().collect();
            (mgr.list_statuses(), map)
        };

        let mut cards = Vec::with_capacity(statuses.len());
        for (idx, status) in statuses.into_iter().enumerate() {
            let manifest = status.manifest;
            let ext_id = manifest.id.clone();
            let toggle_id = manifest.id.clone();
            let display_name_for_msg = manifest.display_name.clone();
            let can_disable = manifest.can_disable;
            let enabled = status.enabled;
            let fields = if enabled {
                schemas.get(&ext_id).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };

            let mut field_rows = Vec::with_capacity(fields.len());
            for (f_idx, field) in fields.into_iter().enumerate() {
                let stored = self
                    .ext_setting_values
                    .get(&(ext_id.clone(), field.key.clone()))
                    .cloned();
                let row = self.render_setting_field(&ext_id, f_idx, &field, stored, window, cx);
                field_rows.push(row);
            }

            cards.push(
                m3_surface_card()
                    .id(("ext-card", idx))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Label::new(manifest.display_name)
                                                    .id(("ext-name-label", idx))
                                                    .text_sm()
                                                    .text_color(fg),
                                            )
                                            .child(m3_status_badge(manifest.kind.label(), cx))
                                            .child(
                                                Label::new(format!("v{}", manifest.version))
                                                    .id(("ext-version-label", idx))
                                                    .text_xs()
                                                    .text_color(muted),
                                            ),
                                    )
                                    .child(
                                        Label::new(manifest.description)
                                            .id(("ext-desc-label", idx))
                                            .text_xs()
                                            .text_color(muted),
                                    )
                                    .when(!manifest.permissions.is_empty(), |el| {
                                        el.child(
                                            div().flex().flex_wrap().gap_1().children(
                                                manifest.permissions.into_iter().map(|perm| {
                                                    m3_chip(perm.label(), false, cx)
                                                }),
                                            ),
                                        )
                                    })
                                    .when_some(status.last_error, |el, err| {
                                        el.child(
                                            Label::new(format!("加载异常：{err}"))
                                                .id(("ext-error-label", idx))
                                                .text_xs()
                                                .text_color(danger),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_end()
                                    .gap_1()
                                    .child(
                                        Switch::new(("ext-toggle", idx))
                                            .checked(enabled)
                                            .disabled(!can_disable)
                                            .on_change(cx.listener(
                                                move |this, checked: &bool, _, cx| {
                                                    match this
                                                        .controller
                                                        .set_extension_enabled(
                                                            &toggle_id, *checked, cx,
                                                        ) {
                                                        Ok(()) => {
                                                            if *checked {
                                                                this.load_ext_settings();
                                                            }
                                                            this.set_feedback(
                                                                format!(
                                                                    "{display_name_for_msg}已{}",
                                                                    if *checked {
                                                                        "启用"
                                                                    } else {
                                                                        "停用"
                                                                    }
                                                                ),
                                                                false,
                                                            );
                                                        }
                                                        Err(err) => {
                                                            this.set_feedback(err.to_string(), true)
                                                        }
                                                    }
                                                    cx.notify();
                                                },
                                            )),
                                    )
                                    .when(!can_disable, |el| {
                                        el.child(m3_chip("核心必选", false, cx))
                                    }),
                            ),
                    )
                    .when(!field_rows.is_empty(), |el| {
                        el.child(m3_separator()).child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .children(field_rows),
                        )
                    }),
            );
        }

        div().flex().flex_col().gap_3().children(cards)
    }

    fn render_setting_field(
        &mut self,
        ext_id: &str,
        field_idx: usize,
        field: &SettingField,
        stored: Option<Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let ext_owned = ext_id.to_owned();
        let key_owned = field.key.clone();

        let control: AnyElement = match &field.kind {
            SettingFieldKind::Toggle { default } => {
                let checked = stored.as_ref().and_then(|v| v.as_bool()).unwrap_or(*default);
                Switch::new(SharedString::from(format!(
                    "ext-field-toggle:{ext_id}:{field_idx}"
                )))
                    .small()
                    .checked(checked)
                    .on_change(cx.listener(move |this, val: &bool, _, cx| {
                        this.save_ext_setting(&ext_owned, &key_owned, json!(*val), None);
                        cx.notify();
                    }))
                    .into_any_element()
            }
            SettingFieldKind::Number { default, min, max } => {
                let current = stored
                    .as_ref()
                    .and_then(|v| v.as_i64())
                    .unwrap_or(*default)
                    .to_string();
                let input = self.ensure_ext_input(
                    ext_id,
                    field,
                    &current,
                    &format!("{min}..{max}"),
                    window,
                    cx,
                );
                let input_save = input.clone();
                let min_v = *min;
                let max_v = *max;
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().w(px(100.0)).child(Input::new(&input)))
                    .child(
                        m3_tonal_button(
                            SharedString::from(format!("ext-field-num-save:{ext_id}:{field_idx}")),
                            "保存",
                            cx,
                        )
                        .small()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let raw = input_save.read(cx).value().trim().to_owned();
                            match raw.parse::<i64>() {
                                Ok(n) if (min_v..=max_v).contains(&n) => {
                                    this.save_ext_setting(
                                        &ext_owned,
                                        &key_owned,
                                        json!(n),
                                        Some("扩展设置已保存"),
                                    );
                                }
                                _ => this.set_feedback(
                                    format!("请输入 {min_v} 到 {max_v} 之间的整数"),
                                    true,
                                ),
                            }
                            cx.notify();
                        })),
                    )
                    .into_any_element()
            }
            SettingFieldKind::Text {
                default,
                placeholder,
            } => {
                let current = stored
                    .as_ref()
                    .and_then(|v| v.as_str())
                    .unwrap_or(default.as_str());
                let input = self.ensure_ext_input(ext_id, field, current, placeholder, window, cx);
                let input_save = input.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().w(px(180.0)).child(Input::new(&input)))
                    .child(
                        m3_tonal_button(
                            SharedString::from(format!("ext-field-txt-save:{ext_id}:{field_idx}")),
                            "保存",
                            cx,
                        )
                        .small()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let val = input_save.read(cx).value().to_string();
                            this.save_ext_setting(
                                &ext_owned,
                                &key_owned,
                                json!(val),
                                Some("扩展设置已保存"),
                            );
                            cx.notify();
                        })),
                    )
                    .into_any_element()
            }
            SettingFieldKind::Select { default, options } => {
                let current = stored
                    .as_ref()
                    .and_then(|v| v.as_str())
                    .unwrap_or(default.as_str())
                    .to_owned();
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(options.iter().enumerate().map(|(o_idx, (val, label))| {
                        let active = current == *val;
                        let ext_c = ext_owned.clone();
                        let key_c = key_owned.clone();
                        let val_c = val.clone();
                        div()
                            .id(SharedString::from(format!(
                                "ext-field-opt:{ext_id}:{field_idx}:{o_idx}"
                            )))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.save_ext_setting(&ext_c, &key_c, json!(val_c.clone()), None);
                                cx.notify();
                            }))
                            .child(m3_chip(label.clone(), active, cx))
                    }))
                    .into_any_element()
            }
            SettingFieldKind::Hotkey { default } => {
                let current = stored
                    .as_ref()
                    .and_then(|v| serde_json::from_value::<HotkeySpec>(v.clone()).ok())
                    .or_else(|| default.clone())
                    .map(|hk| hk.display())
                    .unwrap_or_default();
                let input = self.ensure_ext_input(
                    ext_id,
                    field,
                    &current,
                    "例如：Alt+V",
                    window,
                    cx,
                );
                let input_save = input.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().w(px(140.0)).child(Input::new(&input)))
                    .child(
                        m3_tonal_button(
                            SharedString::from(format!("ext-field-hk-save:{ext_id}:{field_idx}")),
                            "保存",
                            cx,
                        )
                        .small()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let raw = input_save.read(cx).value().trim().to_owned();
                            match HotkeySpec::parse(&raw) {
                                Ok(spec) => match serde_json::to_value(&spec) {
                                    Ok(val) => this.save_ext_setting(
                                        &ext_owned,
                                        &key_owned,
                                        val,
                                        Some("快捷键配置已保存"),
                                    ),
                                    Err(err) => this.set_feedback(err.to_string(), true),
                                },
                                Err(err) => this.set_feedback(err.to_string(), true),
                            }
                            cx.notify();
                        })),
                    )
                    .into_any_element()
            }
        };

        div()
            .id(SharedString::from(format!(
                "ext-field-row:{ext_id}:{field_idx}"
            )))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .min_w_0()
                    .child(
                        Label::new(field.label.clone())
                            .id(SharedString::from(format!(
                                "ext-field-label:{ext_id}:{field_idx}"
                            )))
                            .text_xs()
                            .text_color(fg),
                    )
                    .child(
                        Label::new(field.description.clone())
                            .id(SharedString::from(format!(
                                "ext-field-desc:{ext_id}:{field_idx}"
                            )))
                            .text_xs()
                            .text_color(muted),
                    ),
            )
            .child(control)
            .into_any_element()
    }

    fn render_about(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let info = self.controller.services().storage.info();

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                m3_surface_card()
                    .id("about-brand-card")
                    .content_style(
                        StyleRefinement::default()
                            .rounded(px(16.0))
                            .shadow_none()
                            .p_5()
                            .gap_0(),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .child(
                                img(nianlai_icon_source())
                                    .w(px(56.0))
                                    .h(px(56.0))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                img(nianlai_mascot_source())
                                    .w(px(64.0))
                                    .h(px(64.0))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        Label::new("拈来 Nianlai")
                                            .id("about-app-title")
                                            .text_lg()
                                            .text_color(fg),
                                    )
                                    .child(
                                        Label::new("信手拈来，一键即达")
                                            .id("about-app-slogan")
                                            .text_sm()
                                            .text_color(muted),
                                    )
                                    .child(
                                        Label::new(format!("版本 v{}", env!("CARGO_PKG_VERSION")))
                                            .id("about-app-version")
                                            .text_xs()
                                            .text_color(muted),
                                    ),
                            ),
                    ),
            )
            .child(
                m3_surface_card()
                    .id("about-storage-card")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(m3_section_header("运行模式：", cx))
                            .child(m3_status_badge(info.mode.label(), cx)),
                    )
                    .child(
                        Label::new(format!("数据根目录：{}", info.root_dir.display()))
                            .id("about-data-dir-label")
                            .text_xs()
                            .text_color(muted),
                    )
                    .child(m3_separator())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                m3_filled_pill_button("about-open-data-dir", "打开数据目录")
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        match this.controller.open_data_dir() {
                                            Ok(()) => this.set_feedback(
                                                "已在文件管理器中打开数据目录",
                                                false,
                                            ),
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                m3_tonal_button("about-clear-cache", "清理缓存", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        match this.controller.clear_rebuildable_cache(cx) {
                                            Ok(reclaimed) => this.set_feedback(
                                                format!(
                                                    "缓存已清理，释放 {}",
                                                    format_bytes(reclaimed)
                                                ),
                                                false,
                                            ),
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }
}
