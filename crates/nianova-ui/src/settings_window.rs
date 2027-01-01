//! Standalone 6-tab settings window coexisting with the search window.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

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
use nianova_core::{
    DEFAULT_FONT_SIZE, DEFAULT_SEARCH_AUTO_CLEAR_SECS, DEFAULT_UI_SCALE_PERCENT, IndexScopePreset,
    MAX_FONT_SIZE, MAX_SEARCH_AUTO_CLEAR_SECS, MAX_UI_SCALE_PERCENT, MIN_FONT_SIZE,
    MIN_UI_SCALE_PERCENT, ThemeId,
};
use nianova_ext_sdk::ContextMenuPolicy;
use nianova_index::{
    ExclusionConfig, ExclusionRule, ExclusionRuleKind, IndexMode, VolumeBackendStatusDto,
    preset_rule_packs,
};
use nianova_platform::{PhysRect, PlatformWindow, PlatformWindowShim as _, VolumeDescriptor};

use crate::assets::{
    claim_image, image_source_from_png_bytes, nianova_icon_source, nianova_mascot_source,
    release_image, theme_preview_colors,
};
use crate::design::{
    MOTION_FAST, MOTION_NORMAL, chip, design_tokens, empty_state, ghost_button, nav_item,
    primary_button, scroll_area, secondary_button, section_header, separator, setting_row,
    status_badge, surface_card, tonal_button,
};
use crate::format::{
    exclusion_rule_kind_label, format_bytes, is_valid_global_hotkey, keystroke_to_hotkey_spec,
    truncate_middle_path,
};
use crate::runtime::{
    HOTKEY_OCCUPIED_STATUS_MSG, SettingsTab, UiController, VolumeOverviewSnapshot,
    load_exclusion_config, resolve_search_scope_for_mode,
};
use crate::settings_features::FeatureSubPage;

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
    rest.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    options.extend(rest.into_iter().map(SharedString::from));
    options
}

pub(crate) fn parse_auto_clear_secs(raw: &str) -> std::result::Result<u32, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入 0 到 86400 之间的整数秒数");
    }
    match trimmed.parse::<u32>() {
        Ok(secs) if secs <= MAX_SEARCH_AUTO_CLEAR_SECS => Ok(secs),
        _ => Err("请输入 0 到 86400 之间的整数秒数"),
    }
}

#[derive(PartialEq, Eq)]
struct VolumeSnapshotInputs {
    service_connected: bool,
    statuses: Vec<VolumeBackendStatusDto>,
    observed_volumes: Vec<VolumeDescriptor>,
    file_roots: Vec<PathBuf>,
    max_file_size_set: bool,
}

/// Standard desktop settings window with 6 navigation sections.
pub struct SettingsView {
    pub(crate) controller: UiController,
    active_tab: SettingsTab,
    pub(crate) active_feature_page: Option<FeatureSubPage>,
    pub(crate) active_plugin_id: Option<String>,
    pub(crate) plugin_icon_cache: HashMap<String, Option<ImageSource>>,
    mascot_image: ImageSource,
    window_focus: FocusHandle,
    // General typography state
    font_select: Entity<SelectState<SearchableVec<SharedString>>>,
    auto_clear_secs_input: Entity<InputState>,
    last_auto_clear_secs: u32,
    // Indexing draft state
    draft_roots: Vec<String>,
    root_input: Entity<InputState>,
    preset_pack_names: Vec<String>,
    draft_exclusions: ExclusionConfig,
    new_rule_kind: ExclusionRuleKind,
    new_rule_input: Entity<InputState>,
    max_size_mb_input: Entity<InputState>,
    volume_overview: Option<VolumeOverviewSnapshot>,
    volume_overview_gen: u64,
    volume_snapshot_inputs: Option<VolumeSnapshotInputs>,
    next_rule_seq: u64,
    // Shared inline hotkey capture state
    pub(crate) capturing_hotkey_id: Option<String>,
    // About -> update notes toggle (`None` auto-expands for breaking updates)
    pub(crate) show_update_notes: Option<bool>,
    // Feedback line (message, is_error)
    feedback: Option<(String, bool)>,
    page_anim_gen: u64,
    feedback_anim_gen: u64,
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
        initial_target_phys: PhysRect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(hwnd) = PlatformWindow::extract_hwnd(window) {
            PlatformWindow::set_window_icon_from_exe(hwnd);
            cx.spawn(async move |_, _| {
                let _ =
                    PlatformWindow::set_window_bounds_phys_exact(hwnd, initial_target_phys, false);
            })
            .detach();
        }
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

        let root_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("例如：D:\\Work 或 C:\\Users\\..."));
        let new_rule_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("目录路径、通配符或扩展名（如 *.log）")
        });
        let max_size_mb_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("留空表示不限制");
            if !max_size_str.is_empty() {
                st.set_value(max_size_str, window, cx);
            }
            st
        });
        let initial_auto_clear = controller.services().settings.read().search_auto_clear_secs;
        let last_auto_clear_secs =
            initial_auto_clear.unwrap_or_else(|| DEFAULT_SEARCH_AUTO_CLEAR_SECS.unwrap_or(60));
        let auto_clear_secs_input = cx.new(|cx| {
            let mut st =
                InputState::new(window, cx).placeholder("秒数（0 表示无可见窗口后立即释放）");
            st.set_value(last_auto_clear_secs.to_string(), window, cx);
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
                match this.controller.set_typography(
                    next_family.clone(),
                    font_size,
                    ui_scale_percent,
                    cx,
                ) {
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
                if this.cancel_hotkey_capture(cx) {
                    this.set_feedback("窗口失焦，已取消快捷键录制并恢复原键位", false);
                }
                cx.notify();
            }
        });

        let plugin_icon_cache = {
            let mgr = controller.services().ext_manager.read();
            mgr.list_statuses()
                .into_iter()
                .map(|status| {
                    let id = status.manifest.id;
                    let source = mgr
                        .plugin_icon_png(&id)
                        .map(|bytes| image_source_from_png_bytes(&bytes));
                    (id, source)
                })
                .collect()
        };

        let mascot_image = nianova_mascot_source();
        claim_image(&mascot_image, cx);
        cx.on_release(|view: &mut Self, cx| {
            release_image(&view.mascot_image, cx);
        })
        .detach();

        let mut view = Self {
            controller,
            active_tab: initial_tab,
            active_feature_page: None,
            active_plugin_id: None,
            plugin_icon_cache,
            mascot_image,
            window_focus,
            font_select,
            auto_clear_secs_input,
            last_auto_clear_secs,
            draft_roots,
            root_input,
            preset_pack_names,
            draft_exclusions,
            new_rule_kind: ExclusionRuleKind::GlobPattern,
            new_rule_input,
            max_size_mb_input,
            volume_overview: None,
            volume_overview_gen: 0,
            volume_snapshot_inputs: None,
            next_rule_seq: 1,
            capturing_hotkey_id: None,
            show_update_notes: None,
            feedback: None,
            page_anim_gen: 0,
            feedback_anim_gen: 0,
            _subscriptions: vec![font_sub, activation_sub],
        };
        view.request_volume_snapshot(cx, true);
        view
    }

    pub(crate) fn begin_hotkey_capture(
        &mut self,
        binding_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.controller.begin_hotkey_capture();
        self.capturing_hotkey_id = Some(binding_id);
        self.window_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_hotkey_capture(&mut self, cx: &mut Context<Self>) -> bool {
        self.capturing_hotkey_id = None;
        let failures = self.controller.end_hotkey_capture();
        if failures.is_empty() {
            true
        } else {
            self.set_feedback(
                format!("有 {} 项快捷键被占用，未能恢复", failures.len()),
                true,
            );
            self.controller
                .set_search_status(HOTKEY_OCCUPIED_STATUS_MSG.to_owned(), cx);
            false
        }
    }

    pub(crate) fn reset_hotkey(&mut self, binding_id: &str, cx: &mut Context<Self>) {
        self.cancel_hotkey_capture(cx);
        match self.controller.reset_hotkey_to_default(binding_id, cx) {
            Ok(()) => self.set_feedback("快捷键已恢复默认", false),
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }

    pub(crate) fn retry_hotkey(&mut self, binding_id: &str, cx: &mut Context<Self>) {
        self.cancel_hotkey_capture(cx);
        match self.controller.retry_register_hotkey(binding_id, cx) {
            Ok(()) => self.set_feedback("快捷键已重新注册", false),
            Err(err) => self.set_feedback(format!("重试失败：{err}"), true),
        }
        cx.notify();
    }

    pub(crate) fn retry_all_failed_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.cancel_hotkey_capture(cx);
        let failures = self.controller.retry_all_failed_hotkeys(cx);
        if failures.is_empty() {
            self.set_feedback("全部快捷键已重新注册", false);
        } else {
            self.set_feedback(format!("仍有 {} 项快捷键被占用", failures.len()), true);
        }
        cx.notify();
    }

    pub(crate) fn open_feature_overview(&mut self, cx: &mut Context<Self>) {
        self.page_anim_gen = self.page_anim_gen.wrapping_add(1);
        self.active_feature_page = None;
        self.feedback = None;
        self.cancel_hotkey_capture(cx);
        cx.notify();
    }

    pub(crate) fn open_feature_page(&mut self, page: FeatureSubPage, cx: &mut Context<Self>) {
        self.page_anim_gen = self.page_anim_gen.wrapping_add(1);
        self.active_feature_page = Some(page);
        self.feedback = None;
        self.cancel_hotkey_capture(cx);
        cx.notify();
    }

    pub(crate) fn open_plugins_list(&mut self, cx: &mut Context<Self>) {
        self.page_anim_gen = self.page_anim_gen.wrapping_add(1);
        self.active_plugin_id = None;
        self.feedback = None;
        self.cancel_hotkey_capture(cx);
        cx.notify();
    }

    pub(crate) fn open_plugin_detail(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        self.page_anim_gen = self.page_anim_gen.wrapping_add(1);
        self.active_plugin_id = Some(plugin_id);
        self.feedback = None;
        self.cancel_hotkey_capture(cx);
        cx.notify();
    }

    pub(crate) fn toggle_plugin(
        &mut self,
        ext_id: &str,
        display_name: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if !enabled {
            self.cancel_hotkey_capture(cx);
        }
        match self.controller.set_extension_enabled(ext_id, enabled, cx) {
            Ok(()) => self.set_feedback(
                format!("{display_name}已{}", if enabled { "启用" } else { "停用" }),
                false,
            ),
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }

    pub(crate) fn save_context_menu_policy(
        &mut self,
        policy: ContextMenuPolicy,
        cx: &mut Context<Self>,
    ) {
        match self.controller.save_context_menu_policy(policy, cx) {
            Ok(()) => self.set_feedback("右键菜单配置已保存", false),
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }

    pub(crate) fn save_preview_route(
        &mut self,
        ext: &str,
        provider_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        match self.controller.set_preview_route(ext, provider_id, cx) {
            Ok(()) => self.set_feedback(format!(".{ext} 预览默认方案已更新"), false),
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }

    pub fn set_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.page_anim_gen = self.page_anim_gen.wrapping_add(1);
        self.active_tab = tab;
        self.active_feature_page = None;
        self.active_plugin_id = None;
        self.feedback = None;
        self.cancel_hotkey_capture(cx);
        if tab == SettingsTab::Indexing {
            self.request_volume_snapshot(cx, true);
        }
        cx.notify();
    }

    /// Triggers a repaint so live index statistics update immediately.
    pub fn refresh_index_status(&mut self, cx: &mut Context<Self>) {
        if self.active_tab == SettingsTab::Indexing {
            self.request_volume_snapshot(cx, false);
        }
        cx.notify();
    }

    /// Triggers a repaint so update progress, badges, and actions refresh immediately.
    pub fn refresh_update_state(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    pub(crate) fn set_feedback(&mut self, msg: impl Into<String>, is_error: bool) {
        self.feedback = Some((msg.into(), is_error));
        self.feedback_anim_gen = self.feedback_anim_gen.wrapping_add(1);
    }

    fn header_title(&self) -> &'static str {
        match (
            self.active_tab,
            self.active_feature_page,
            &self.active_plugin_id,
        ) {
            (SettingsTab::Features, Some(FeatureSubPage::Hotkeys), _) => "功能 · 快捷键",
            (SettingsTab::Features, Some(FeatureSubPage::ContextMenu), _) => "功能 · 右键菜单",
            (SettingsTab::Features, Some(FeatureSubPage::Preview), _) => "功能 · 文件预览",
            (SettingsTab::Plugins, _, Some(_)) => "插件详情",
            (tab, _, _) => tab.label(),
        }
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
            self.set_feedback(
                format!("已展开预置规则包「{pack_name}」，点击保存规则后生效"),
                false,
            );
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
        let mut pattern = self.new_rule_input.read(cx).value().trim().to_owned();
        if pattern.is_empty() {
            self.set_feedback("请输入有效的排除规则内容", true);
            cx.notify();
            return;
        }
        if self.new_rule_kind == ExclusionRuleKind::Extension {
            pattern = pattern
                .strip_prefix("*.")
                .unwrap_or(&pattern)
                .trim_start_matches('.')
                .to_lowercase();
            if pattern.is_empty() || pattern.contains(['*', '?', '/', '\\', '.']) {
                self.set_feedback("请输入单个扩展名，例如 log 或 *.log", true);
                cx.notify();
                return;
            }
        }
        let id = format!(
            "custom.v2.{}.{}",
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
            Ok(reply) => {
                let saved = self.draft_exclusions.clone();
                self.set_feedback("规则已保存，正在更新索引…", false);
                cx.spawn(async move |weak, cx| {
                    let Ok(result) = reply.recv().await else {
                        return;
                    };
                    let _ = weak.update(cx, |this, cx| {
                        if this.draft_exclusions != saved {
                            return;
                        }
                        match result {
                            Ok(diff) => {
                                let mut parts = vec!["规则已保存".to_owned()];
                                if diff.newly_excluded_count > 0 {
                                    parts.push(format!("移除 {} 项", diff.newly_excluded_count));
                                }
                                if this.controller.services().settings.read().index_paused
                                    && diff.has_removals
                                {
                                    parts.push("恢复索引后补扫".to_owned());
                                } else if diff.needs_full_rescan {
                                    parts.push("已请求后台重建索引".to_owned());
                                } else if !diff.removed_dirs.is_empty() {
                                    parts.push(format!(
                                        "已请求补扫 {} 个目录",
                                        diff.removed_dirs.len()
                                    ));
                                }
                                if let Some(message) = this.blocking_rule_message() {
                                    parts.push(message);
                                }
                                this.set_feedback(parts.join(" · "), false);
                            }
                            Err(err) => {
                                this.set_feedback(format!("规则已保存，更新索引失败：{err}"), true)
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }

    fn request_volume_snapshot(&mut self, cx: &mut Context<Self>, force: bool) {
        let services = self.controller.services();
        let service_connected = services.index_engine.is_service_connected();
        let inputs = {
            let settings = services.settings.read();
            VolumeSnapshotInputs {
                service_connected,
                statuses: services.index_engine.volume_statuses(),
                observed_volumes: services.index_engine.observed_volumes(),
                file_roots: resolve_search_scope_for_mode(
                    &settings,
                    &services.search_locations,
                    service_connected,
                )
                .file_roots,
                max_file_size_set: settings.max_file_size_bytes.is_some(),
            }
        };
        if !force && self.volume_snapshot_inputs.as_ref() == Some(&inputs) {
            return;
        }
        self.volume_snapshot_inputs = Some(inputs);
        self.volume_overview_gen = self.volume_overview_gen.wrapping_add(1);
        let probe_gen = self.volume_overview_gen;
        let rx = self.controller.volume_descriptors_snapshot(cx);
        cx.spawn(async move |weak, cx| {
            let snapshot = rx.recv().await;
            let _ = weak.update(cx, |this, cx| {
                if this.volume_overview_gen == probe_gen {
                    match snapshot {
                        Ok(snapshot) => this.volume_overview = Some(snapshot),
                        Err(_) => this.volume_snapshot_inputs = None,
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn select_index_scope_preset(&mut self, preset: IndexScopePreset, cx: &mut Context<Self>) {
        if self
            .controller
            .services()
            .settings
            .read()
            .index_scope_preset
            == preset
        {
            return;
        }
        match self.controller.set_index_scope_preset(preset, cx) {
            Ok(reply) => {
                self.set_feedback("正在切换索引范围…", false);
                cx.spawn(async move |weak, cx| {
                    let Ok(result) = reply.recv().await else {
                        return;
                    };
                    let _ = weak.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                this.draft_roots = this
                                    .controller
                                    .services()
                                    .settings
                                    .read()
                                    .index_roots
                                    .clone();
                                this.set_feedback("索引范围已更新", false);
                                this.request_volume_snapshot(cx, true);
                            }
                            Err(err) => {
                                this.set_feedback(format!("切换索引范围失败：{err}"), true);
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }

    fn render_scope_preset_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.primary;
        let current = self
            .controller
            .services()
            .settings
            .read()
            .index_scope_preset;

        let options = [
            (
                IndexScopePreset::SmartAllLocal,
                "智能全盘（推荐）",
                "服务在线时覆盖本地 NTFS 固定盘（USN 秒级索引）；离线时回退到用户目录与非系统数据盘，避免扫描 C:\\Windows。使用只读 mmap 低内存映射，空闲时自动释放。",
            ),
            (
                IndexScopePreset::UserOnly,
                "仅用户常用目录",
                "仅索引桌面、文档、下载、图片、视频、音乐等用户常用目录，并合并下方手动添加的目录。",
            ),
            (
                IndexScopePreset::CustomOnly,
                "仅手动指定目录",
                "严格按下方「索引根目录」列表索引（为空则不自动索引目录），适合精确控制索引范围。",
            ),
        ];

        let mut card = surface_card(cx)
            .id("indexing-scope-preset-card")
            .child(section_header("默认索引范围", cx))
            .child(
                Label::new("选择默认索引覆盖策略；下方「索引根目录」中的手动目录会在「智能全盘」和「仅用户常用目录」模式下叠加生效。")
                    .id("index-scope-card-desc")
                    .text_xs()
                    .text_color(muted),
            );

        for (idx, (preset, title, desc)) in options.into_iter().enumerate() {
            let selected = current == preset;
            card = card.child(
                div()
                    .id(("index-scope-option", idx))
                    .cursor_pointer()
                    .p_3()
                    .rounded(px(12.0))
                    .bg(if selected { accent.opacity(0.08) } else { bg })
                    .border_1()
                    .border_color(if selected { accent } else { border })
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_index_scope_preset(preset, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                Label::new(title)
                                    .id(("index-scope-title", idx))
                                    .text_sm()
                                    .text_color(fg),
                            )
                            .when(selected, |el| el.child(status_badge("当前范围", cx)))
                            .when(!selected, |el| el.child(chip("点击启用", false, cx))),
                    )
                    .child(
                        Label::new(desc)
                            .id(("index-scope-desc", idx))
                            .text_xs()
                            .text_color(muted),
                    ),
            );
        }
        card.into_any_element()
    }

    fn render_local_volumes_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let mut card = surface_card(cx).id("indexing-local-volumes-card").child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(section_header("本地磁盘状态", cx))
                .when_some(self.volume_overview.as_ref(), |el, overview| {
                    el.child(if overview.service_connected {
                        status_badge("索引服务已连接", cx)
                    } else {
                        chip("本地目录回退模式", false, cx)
                    })
                }),
        );

        match self.volume_overview.as_ref() {
            None => {
                card = card.child(
                    Label::new("正在读取本地磁盘信息…")
                        .id("local-volumes-loading")
                        .text_xs()
                        .text_color(muted),
                );
            }
            Some(overview) => {
                let rows = local_volume_rows(overview);
                if rows.is_empty() {
                    card = card.child(empty_state(
                        "未发现本地固定磁盘",
                        "请确认固定磁盘已连接并分配盘符",
                    ));
                } else {
                    card = card.child(div().flex().flex_col().gap_2().children(
                        rows.into_iter().enumerate().map(|(idx, row)| {
                            div()
                                .id(("local-vol-row", idx))
                                .px_3()
                                .py_2()
                                .rounded(px(12.0))
                                .bg(bg)
                                .border_1()
                                .border_color(border)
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
                                            Label::new(row.drive_root_label)
                                                .id(("local-vol-root", idx))
                                                .text_sm()
                                                .text_color(fg),
                                        )
                                        .child(
                                            Label::new(row.fs_label)
                                                .id(("local-vol-fs", idx))
                                                .text_xs()
                                                .text_color(muted),
                                        )
                                        .child(chip(row.medium_label, false, cx))
                                        .child(if row.status_active {
                                            status_badge(row.status_label, cx)
                                        } else {
                                            chip(row.status_label, false, cx)
                                        }),
                                )
                                .when_some(row.reason, |el, reason| {
                                    el.child(
                                        Label::new(reason)
                                            .id(("local-vol-reason", idx))
                                            .text_xs()
                                            .text_color(muted),
                                    )
                                })
                                .when(row.hdd_hint, |el| {
                                    el.child(
                                        Label::new("已启用单线程防卡顿扫描")
                                            .id(("local-vol-hdd-hint", idx))
                                            .text_xs()
                                            .text_color(muted),
                                    )
                                })
                        }),
                    ));
                }
            }
        }
        card.into_any_element()
    }

    fn add_root(&mut self, path: String, cx: &mut Context<Self>) -> bool {
        let root = std::path::Path::new(&path);
        if !valid_local_root(root) {
            self.set_feedback("请使用本地磁盘的绝对路径，不支持网络路径或相对目录", true);
            cx.notify();
            return false;
        }
        let mut roots = self.draft_roots.clone();
        if !insert_root(&mut roots, path) {
            self.set_feedback("该目录或其上级目录已在索引列表中", false);
            cx.notify();
            return false;
        }
        self.draft_roots = roots;
        self.save_roots(cx);
        true
    }

    fn blocking_rule_message(&self) -> Option<String> {
        self.draft_roots.iter().find_map(|root| {
            let rule = self
                .draft_exclusions
                .blocking_root_rule(std::path::Path::new(root))
                .ok()??;
            Some(format!(
                "{} 被{}规则「{}」排除，可在下方停用该规则",
                truncate_middle_path(root, 32),
                rule.source_pack.as_deref().unwrap_or("自定义"),
                rule.pattern
            ))
        })
    }

    fn save_roots(&mut self, cx: &mut Context<Self>) {
        let result = self
            .controller
            .save_index_roots(self.draft_roots.clone(), cx);
        self.track_root_save(result, cx);
    }

    fn track_root_save(
        &mut self,
        result: anyhow::Result<async_channel::Receiver<anyhow::Result<()>>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(result) => {
                self.set_feedback("正在保存索引目录…", false);
                cx.spawn(async move |weak, cx| {
                    let Ok(result) = result.recv().await else {
                        return;
                    };
                    let _ = weak.update(cx, |this, cx| {
                        match result {
                            Ok(()) => this.set_feedback(
                                this.blocking_rule_message()
                                    .unwrap_or_else(|| "索引目录已保存".into()),
                                false,
                            ),
                            Err(err) => {
                                this.draft_roots = this
                                    .controller
                                    .services()
                                    .settings
                                    .read()
                                    .index_roots
                                    .clone();
                                this.set_feedback(err.to_string(), true);
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(err) => self.set_feedback(err.to_string(), true),
        }
        cx.notify();
    }
}

fn valid_local_root(path: &std::path::Path) -> bool {
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    use std::path::Prefix;
    matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

fn insert_root(roots: &mut Vec<String>, path: String) -> bool {
    fn key(path: &str) -> std::path::PathBuf {
        let path = path.strip_prefix(r"\\?\").unwrap_or(path).to_lowercase();
        std::path::PathBuf::from(path)
    }
    let new = key(&path);
    if roots.iter().any(|root| new.starts_with(key(root))) {
        return false;
    }
    roots.retain(|root| !key(root).starts_with(&new));
    roots.push(path);
    true
}

struct LocalVolumeRowData {
    drive_root_label: String,
    fs_label: String,
    medium_label: &'static str,
    status_label: &'static str,
    status_active: bool,
    reason: Option<String>,
    hdd_hint: bool,
}

fn is_cjk(ch: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&ch)
}

fn path_drive_key(raw: &str) -> Option<String> {
    let stripped = raw.trim().strip_prefix(r"\\?\").unwrap_or(raw.trim());
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        Some(format!("{letter}:"))
    } else {
        None
    }
}

/// Returns the drive-letter root (`X:\`) for a volume's mount points, if present.
fn volume_drive_root(vol: &nianova_platform::VolumeDescriptor) -> Option<PathBuf> {
    for mount in &vol.mount_paths {
        let raw = mount.to_string_lossy();
        let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        if let Some(key) = path_drive_key(stripped) {
            let rest = stripped[2..].replace('/', "\\");
            if rest.is_empty() || rest == "\\" {
                return Some(PathBuf::from(format!("{key}\\")));
            }
        }
    }
    None
}

fn normalized_path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s);
    s.trim_end_matches('/').to_ascii_lowercase()
}

/// Whether a scope root covers the drive or lies inside the drive.
fn scope_overlaps_drive(scope_root: &Path, drive_root: &Path) -> bool {
    let r = normalized_path_key(scope_root);
    let d = normalized_path_key(drive_root);
    if r.is_empty() || d.is_empty() {
        return false;
    }
    d == r || d.starts_with(&format!("{r}/")) || r.starts_with(&format!("{d}/"))
}

fn dir_fallback_reason_zh(reason: &str) -> String {
    if let Some(open) = reason.rfind('(') {
        let tail = reason[open + 1..].trim_end_matches(')').trim();
        if !tail.is_empty() && tail.chars().any(is_cjk) {
            return tail.to_owned();
        }
    }
    if reason.chars().any(is_cjk) {
        return reason.to_owned();
    }
    match reason.trim() {
        "unsupported volume" => "卷文件系统不支持 USN 日志".to_owned(),
        other if other.is_empty() => "已降级为目录扫描模式".to_owned(),
        other => format!("USN 不可用（{other}）"),
    }
}

fn local_volume_rows(overview: &VolumeOverviewSnapshot) -> Vec<LocalVolumeRowData> {
    let mut vols: Vec<(String, PathBuf, &nianova_platform::VolumeDescriptor)> = overview
        .volumes
        .iter()
        .filter(|v| !v.is_removable)
        .filter_map(|v| {
            let root = volume_drive_root(v)?;
            let key = path_drive_key(&root.to_string_lossy())?;
            Some((key, root, v))
        })
        .collect();
    vols.sort_by(|a, b| a.0.cmp(&b.0));
    vols.dedup_by(|a, b| a.0 == b.0);

    vols.into_iter()
        .map(|(key, drive_root, vol)| {
            let medium_label = match vol.incurs_seek_penalty {
                Some(false) => "SSD",
                Some(true) => "机械硬盘 HDD",
                None => "本地磁盘",
            };
            let is_hdd = vol.incurs_seek_penalty == Some(true);
            let service_status = overview.statuses.iter().find(|status| {
                let raw = match status {
                    VolumeBackendStatusDto::UsnMft { volume }
                    | VolumeBackendStatusDto::DirFallback { volume, .. } => volume.as_str(),
                };
                path_drive_key(raw).as_deref() == Some(key.as_str())
            });

            let (status_label, status_active, reason, hdd_hint) = match service_status {
                Some(VolumeBackendStatusDto::UsnMft { .. }) => {
                    ("NTFS USN 实时索引", true, None, false)
                }
                Some(VolumeBackendStatusDto::DirFallback { reason, .. }) => {
                    let reason_text = dir_fallback_reason_zh(reason);
                    ("目录监听", false, Some(reason_text), is_hdd)
                }
                None => {
                    let in_scope = overview
                        .file_roots
                        .iter()
                        .any(|root| scope_overlaps_drive(root, &drive_root));
                    if !in_scope {
                        (
                            "未纳入范围",
                            false,
                            Some("当前索引范围未包含此磁盘".to_owned()),
                            false,
                        )
                    } else {
                        let reason = if !overview.service_connected {
                            "索引服务未连接，使用本地目录监听与 mmap 回退".to_owned()
                        } else if overview.max_file_size_set {
                            "已设置文件大小上限，目录扫描以读取完整文件元数据".to_owned()
                        } else if !vol.supports_usn || !vol.fs_name.eq_ignore_ascii_case("NTFS") {
                            "非 NTFS 或文件系统不支持 USN 日志".to_owned()
                        } else {
                            "索引服务正在初始化该卷，暂用目录监听".to_owned()
                        };
                        ("目录监听", false, Some(reason), is_hdd)
                    }
                }
            };

            LocalVolumeRowData {
                drive_root_label: drive_root.to_string_lossy().into_owned(),
                fs_label: if vol.fs_name.trim().is_empty() {
                    "未知文件系统".to_owned()
                } else {
                    vol.fs_name.clone()
                },
                medium_label,
                status_label,
                status_active,
                reason,
                hdd_hint,
            }
        })
        .collect()
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let surface = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let danger = theme.danger;

        let active_tab = self.active_tab;
        let header_title = self.header_title();
        let feedback = self.feedback.clone();

        let page_content: AnyElement = match active_tab {
            SettingsTab::General => self.render_general(cx).into_any_element(),
            SettingsTab::Indexing => self.render_indexing(cx).into_any_element(),
            SettingsTab::Features => self.render_features(cx),
            SettingsTab::Appearance => self.render_appearance(cx).into_any_element(),
            SettingsTab::Plugins => self.render_plugins(window, cx),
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
                    if this.cancel_hotkey_capture(cx) {
                        this.set_feedback("已取消快捷键修改", false);
                    }
                    cx.notify();
                    return;
                }
                let Some(spec) = keystroke_to_hotkey_spec(&ev.keystroke) else {
                    return;
                };
                if !is_valid_global_hotkey(&spec) {
                    this.set_feedback(
                        "请包含 Ctrl / Alt / Shift / Win 修饰键，或使用 F1–F24",
                        true,
                    );
                    cx.notify();
                    return;
                }
                let check_result = {
                    let mgr = this.controller.services().ext_manager.read();
                    let hotkeys = mgr.hotkeys();
                    let unchanged = mgr
                        .all_hotkey_slots()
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
                        if this.cancel_hotkey_capture(cx) {
                            this.set_feedback("快捷键未变化", false);
                        }
                        cx.notify();
                        return;
                    }
                    Err(owner) => {
                        this.set_feedback(
                            format!("{} 与「{owner}」冲突，请更换组合键", spec.display()),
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
                        let restore_failures = this.controller.end_hotkey_capture();
                        if restore_failures.is_empty() {
                            this.set_feedback(format!("快捷键已更新为 {}", spec.display()), false);
                        } else {
                            this.set_feedback(
                                format!(
                                    "已更新为 {}，但有 {} 项快捷键被占用",
                                    spec.display(),
                                    restore_failures.len()
                                ),
                                true,
                            );
                            this.controller
                                .set_search_status(HOTKEY_OCCUPIED_STATUS_MSG.to_owned(), cx);
                        }
                    }
                    Err(err) => {
                        this.set_feedback(format!("{} {err}，请更换组合键", spec.display()), true);
                    }
                }
                cx.notify();
            }))
            // Left navigation sidebar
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
                                img(nianova_icon_source())
                                    .w(px(26.0))
                                    .h(px(26.0))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                Label::new("Nianova 设置")
                                    .id("settings-sidebar-brand")
                                    .text_sm()
                                    .text_color(fg),
                            ),
                    )
                    .children(SettingsTab::all().iter().copied().map(|tab| {
                        let selected = tab == active_tab;
                        let show_dot = tab == SettingsTab::About
                            && crate::settings_about::has_pending_update_badge(
                                self.controller.services().updater.as_ref(),
                            );
                        let item =
                            nav_item(("settings-nav", tab as usize), tab.label(), selected, cx)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_tab(tab, cx);
                                }));
                        if show_dot {
                            div()
                                .relative()
                                .w_full()
                                .child(item)
                                .child(
                                    div()
                                        .w(px(7.0))
                                        .h(px(7.0))
                                        .rounded_full()
                                        .bg(cx.theme().primary)
                                        .absolute()
                                        .right_3()
                                        .top(px(14.0)),
                                )
                                .into_any_element()
                        } else {
                            item.into_any_element()
                        }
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
                            .gap_3()
                            .child(
                                Label::new(header_title)
                                    .id("settings-header-title")
                                    .flex_shrink_0()
                                    .text_lg()
                                    .text_color(fg),
                            )
                            .when_some(feedback, |el, (msg, is_error)| {
                                let content = if is_error {
                                    div()
                                        .min_w_0()
                                        .max_w(px(520.0))
                                        .px_3()
                                        .py_1()
                                        .rounded(px(10.0))
                                        .bg(danger.opacity(0.12))
                                        .border_1()
                                        .border_color(danger.opacity(0.30))
                                        .child(
                                            Label::new(msg)
                                                .id("settings-feedback-error")
                                                .text_xs()
                                                .text_color(danger)
                                                .whitespace_normal(),
                                        )
                                        .into_any_element()
                                } else {
                                    div()
                                        .min_w_0()
                                        .max_w(px(460.0))
                                        .child(status_badge(msg, cx))
                                        .into_any_element()
                                };
                                el.child(
                                    div()
                                        .id("settings-feedback-banner")
                                        .flex()
                                        .min_w_0()
                                        .child(content)
                                        .with_animation(
                                            ("settings-feedback-enter", self.feedback_anim_gen),
                                            Animation::new(MOTION_FAST)
                                                .with_easing(ease_out_quint()),
                                            |el, delta| {
                                                el.opacity(delta).mt(px((1.0 - delta) * 4.0))
                                            },
                                        ),
                                )
                            }),
                    )
                    .child(
                        scroll_area("settings-scroll-body").p_6().child(
                            div()
                                .id("settings-page-content")
                                .w_full()
                                .child(page_content)
                                .with_animation(
                                    ("settings-page-enter", self.page_anim_gen),
                                    Animation::new(MOTION_NORMAL).with_easing(ease_out_quint()),
                                    |el, delta| el.opacity(delta).pt(px((1.0 - delta) * 6.0)),
                                ),
                        ),
                    ),
            )
    }
}

impl SettingsView {
    fn render_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let (
            auto_launch,
            index_paused,
            auto_clear_secs,
            font_family,
            font_size,
            ui_scale_percent,
            effective_px,
        ) = {
            let s = self.controller.services().settings.read();
            (
                s.auto_launch,
                s.index_paused,
                s.search_auto_clear_secs,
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
                surface_card(cx).id("general-autolaunch-card").child(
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
                                .child(section_header("开机自动启动", cx))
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
                surface_card(cx).id("general-pause-card").child(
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
                                .child(section_header("暂停后台索引", cx))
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
                                                "已请求暂停后台索引"
                                            } else {
                                                "已请求恢复后台索引"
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
            .child({
                let mut card = surface_card(cx).id("general-auto-clear-card").child(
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
                                .child(section_header("后台自动释放内存", cx))
                                .child(
                                    Label::new("所有窗口关闭或隐藏超过设定时间后，自动销毁隐藏的搜索窗、清空搜索词并释放后台内存")
                                        .id("general-auto-clear-desc")
                                        .text_xs()
                                        .text_color(muted),
                                ),
                        )
                        .child(
                            Switch::new("settings-auto-clear-switch")
                                .checked(auto_clear_secs.is_some())
                                .on_change(cx.listener(|this, checked: &bool, window, cx| {
                                    if *checked {
                                        let secs = this.last_auto_clear_secs;
                                        match this.controller.set_search_auto_clear(Some(secs), cx)
                                        {
                                            Ok(()) => {
                                                this.auto_clear_secs_input.update(cx, |st, cx| {
                                                    st.set_value(secs.to_string(), window, cx)
                                                });
                                                this.set_feedback(
                                                    format!("已开启后台自动释放内存（{secs} 秒）"),
                                                    false,
                                                );
                                            }
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                    } else {
                                        match this.controller.set_search_auto_clear(None, cx) {
                                            Ok(()) => {
                                                this.set_feedback("已关闭后台自动释放内存", false)
                                            }
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                    }
                                    cx.notify();
                                })),
                        ),
                );
                if let Some(current_secs) = auto_clear_secs {
                    let presets = [
                        (0u32, "立即"),
                        (15, "15 秒"),
                        (30, "30 秒"),
                        (60, "1 分钟"),
                        (180, "3 分钟"),
                        (300, "5 分钟"),
                    ];
                    card = card
                        .child(
                            div().flex().flex_wrap().items_center().gap_2().children(
                                presets
                                    .into_iter()
                                    .enumerate()
                                    .map(|(idx, (preset, label))| {
                                        let btn = if current_secs == preset {
                                            primary_button(
                                                ("general-auto-clear-preset", idx),
                                                label,
                                                cx,
                                            )
                                        } else {
                                            secondary_button(
                                                ("general-auto-clear-preset", idx),
                                                label,
                                                cx,
                                            )
                                        };
                                        btn.small().on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.last_auto_clear_secs = preset;
                                                this.auto_clear_secs_input.update(cx, |st, cx| {
                                                    st.set_value(preset.to_string(), window, cx)
                                                });
                                                match this
                                                    .controller
                                                    .set_search_auto_clear(Some(preset), cx)
                                                {
                                                    Ok(()) => this.set_feedback(
                                                        if preset == 0 {
                                                            "已设为无可见窗口后立即释放".to_owned()
                                                        } else {
                                                            format!(
                                                                "已设为无可见窗口 {preset} 秒后自动释放"
                                                            )
                                                        },
                                                        false,
                                                    ),
                                                    Err(err) => {
                                                        this.set_feedback(err.to_string(), true)
                                                    }
                                                }
                                                cx.notify();
                                            },
                                        ))
                                    }),
                            ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_3()
                                .child(
                                    Label::new("自定义时间（秒）")
                                        .id("general-auto-clear-custom-label")
                                        .text_xs()
                                        .text_color(fg),
                                )
                                .child(
                                    div()
                                        .w(px(140.0))
                                        .child(Input::new(&self.auto_clear_secs_input)),
                                )
                                .child(
                                    tonal_button("general-auto-clear-apply", "应用", cx).on_click(
                                        cx.listener(|this, _, _window, cx| {
                                            let raw = this
                                                .auto_clear_secs_input
                                                .read(cx)
                                                .value()
                                                .to_string();
                                            match parse_auto_clear_secs(&raw) {
                                                Ok(secs) => {
                                                    this.last_auto_clear_secs = secs;
                                                    match this
                                                        .controller
                                                        .set_search_auto_clear(Some(secs), cx)
                                                    {
                                                        Ok(()) => this.set_feedback(
                                                            if secs == 0 {
                                                                "已设为无可见窗口后立即释放".to_owned()
                                                            } else {
                                                                format!(
                                                                    "已设为无可见窗口 {secs} 秒后自动释放"
                                                                )
                                                            },
                                                            false,
                                                        ),
                                                        Err(err) => {
                                                            this.set_feedback(err.to_string(), true)
                                                        }
                                                    }
                                                }
                                                Err(err) => this.set_feedback(err, true),
                                            }
                                            cx.notify();
                                        }),
                                    ),
                                ),
                        );
                }
                card
            })
            .child(
                surface_card(cx)
                    .id("general-display-card")
                    .child(section_header("字体与显示缩放", cx))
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
                                        secondary_button("general-font-size-dec", "-", cx)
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
                                        secondary_button("general-font-size-inc", "+", cx)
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
                                                primary_button(
                                                    ("general-font-size-preset", idx),
                                                    format!("{preset}"),
                                                    cx,
                                                )
                                            } else {
                                                secondary_button(
                                                    ("general-font-size-preset", idx),
                                                    format!("{preset}"),
                                                    cx,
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
                                                            format!("字体大小已调整为 {preset} px"),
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
                                        secondary_button("general-ui-scale-dec", "-", cx)
                                            .small()
                                            .disabled(ui_scale_percent <= MIN_UI_SCALE_PERCENT)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let next =
                                                    ui_scale_percent.saturating_sub(5).clamp(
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
                                        secondary_button("general-ui-scale-inc", "+", cx)
                                            .small()
                                            .disabled(ui_scale_percent >= MAX_UI_SCALE_PERCENT)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let next =
                                                    ui_scale_percent.saturating_add(5).clamp(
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
                                                primary_button(
                                                    ("general-ui-scale-preset", idx),
                                                    format!("{preset}%"),
                                                    cx,
                                                )
                                            } else {
                                                secondary_button(
                                                    ("general-ui-scale-preset", idx),
                                                    format!("{preset}%"),
                                                    cx,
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
                    .child(separator())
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
                                        Label::new("预览：轻量极速，一键即达 · Nianova 0123456789")
                                            .id("general-typography-preview")
                                            .text_base()
                                            .text_color(fg),
                                    ),
                            )
                            .child(
                                ghost_button("general-typography-reset", "恢复默认", cx)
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
                surface_card(cx).id("general-mode-card").child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section_header("运行模式与数据位置", cx))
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
                                .child(status_badge(info.mode.label(), cx)),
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
                surface_card(cx)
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
                                    .child(section_header("当前索引模式", cx))
                                    .child(
                                        Label::new(format!(
                                            "共 {} 个文件 · {} 个目录 · {} 个程序{}{}",
                                            stats.file_count,
                                            stats.dir_count,
                                            stats.app_count,
                                            if stats.offline_roots > 0 { format!(" · {} 个目录离线", stats.offline_roots) } else { String::new() },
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
                            .child(status_badge(stats.mode.label(), cx)),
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
                                        chip(format!("{volume} · USN/MFT"), true, cx)
                                    }
                                    VolumeBackendStatusDto::DirFallback { volume, reason } => chip(
                                        format!("{volume} · 目录回退（{reason}）"),
                                        false,
                                        cx,
                                    ),
                                })),
                        )
                    }),
            )
            .child(self.render_scope_preset_card(cx))
            .child(self.render_local_volumes_card(cx))
            // Index roots card
            .child(
                surface_card(cx)
                    .id("indexing-roots-card")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(section_header("索引根目录", cx))
                            .child(
                                primary_button("pick-root-btn", "选择文件夹", cx)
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
                                                this.add_root(picked_str, cx);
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
                                let root_path = root.clone();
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
                                    .when(stats.offline_roots > 0, |row| row.child(
                                        ghost_button(("rebind-root-btn", idx), "重新绑定当前卷", cx).small()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let result = this.controller.rebind_index_root(root_path.clone(), cx);
                                                this.track_root_save(result, cx);
                                            }))
                                    ))
                                    .child(
                                        ghost_button(("rm-root-btn", idx), "移除", cx)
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
                                el.child(empty_state(
                                    "尚未配置索引目录",
                                    "点击“选择文件夹”添加要索引的目录",
                                ))
                            }),
                    )
                    .child(separator())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(Input::new(&self.root_input)))
                            .child(
                                tonal_button("add-root-btn", "添加目录", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let path =
                                            this.root_input.read(cx).value().trim().to_owned();
                                        if path.is_empty() {
                                            return;
                                        }
                                        if this.add_root(path, cx) {
                                            this.root_input.update(cx, |st, cx| st.set_value("", window, cx));
                                        }
                                    })),
                            ),
                    ),
            )
            // Exclusion rules card
            .child(
                surface_card(cx)
                    .id("indexing-exclusions-card")
                    .child(section_header("排除规则", cx))
                    .child(Label::new("通配符 * 匹配单层，** 可跨目录，末尾 / 仅匹配目录。开发目录预设不排除手动指定的根目录。")
                        .id("index-rule-help").text_xs().text_color(fg))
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
                                    } else if matching.iter().any(|r| r.enabled) {
                                        format!("{pack} · 部分启用")
                                    } else {
                                        format!("{pack} · 已停用")
                                    };
                                    let btn = if is_on {
                                        primary_button(("preset-pack-btn", idx), label, cx)
                                    } else {
                                        secondary_button(("preset-pack-btn", idx), label, cx)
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
                                    .flex_col()
                                    .gap_1()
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
                                    )
                                    .when(
                                        self.draft_exclusions.max_file_size_bytes.is_some()
                                            || !self
                                                .max_size_mb_input
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .is_empty(),
                                        |el| {
                                            el.child(
                                                Label::new("开启文件大小上限会使 NTFS 卷改用目录扫描模式（无法使用秒级 USN 日志）")
                                                    .id("excl-maxsize-usn-hint")
                                                    .text_xs()
                                                    .text_color(muted),
                                            )
                                        },
                                    ),
                            ),
                    )
                    .child(separator())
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
                                                .child(chip(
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
                                tonal_button("add-rule-btn", "添加规则", cx)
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
                                        .child(chip(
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
                                            ghost_button(("rm-rule-btn", idx), "删除", cx)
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
                                primary_button("save-rules-btn", "保存规则", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_exclusions(cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_appearance(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tokens = design_tokens(cx);
        let surface = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.primary;

        let active_theme = self.controller.services().settings.read().theme;
        let animations_enabled = self
            .controller
            .services()
            .settings
            .read()
            .animations_enabled;

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                surface_card(cx).id("appearance-intro-card").child(
                    Label::new(
                        "所有 6 套主题共用同一套静态品牌图标（猫耳放大镜），仅切换界面配色。",
                    )
                    .id("appearance-intro-label")
                    .text_xs()
                    .text_color(muted),
                ),
            )
            .child(div().flex().flex_wrap().gap_3().children(
                ThemeId::all().iter().copied().enumerate().map(|(idx, id)| {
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
                        .rounded(px(tokens.card_radius))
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
                                    div().flex_1().h(px(14.0)).rounded(px(6.0)).bg(sw_secondary),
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
                                .when(selected, |el| el.child(status_badge("当前", cx))),
                        )
                }),
            ))
            .child(
                surface_card(cx)
                    .id("appearance-animations-card")
                    .child(setting_row(
                        "appearance-animations-row",
                        "启用界面动画",
                        Some(SharedString::from(
                            "开启窗口切换、搜索结果过渡、菜单弹出、面板展开与切页动画；关闭后界面即时响应且零动画帧开销",
                        )),
                        Switch::new("appearance-animations-switch")
                            .accessibility_label("启用界面动画")
                            .checked(animations_enabled)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                match this.controller.set_animations_enabled(*checked, cx) {
                                    Ok(()) => this.set_feedback(
                                        if *checked {
                                            "已开启界面动画"
                                        } else {
                                            "已关闭界面动画"
                                        },
                                        false,
                                    ),
                                    Err(err) => this.set_feedback(err.to_string(), true),
                                }
                                cx.notify();
                            })),
                        cx,
                    )),
            )
    }

    fn render_about(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tokens = design_tokens(cx);
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let info = self.controller.services().storage.info();

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                surface_card(cx)
                    .id("about-brand-card")
                    .content_style(
                        StyleRefinement::default()
                            .rounded(px(tokens.card_radius))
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
                                img(nianova_icon_source())
                                    .w(px(56.0))
                                    .h(px(56.0))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                img(self.mascot_image.clone())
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
                                        Label::new("Nianova")
                                            .id("about-app-title")
                                            .text_lg()
                                            .text_color(fg),
                                    )
                                    .child(
                                        Label::new("轻量极速，一键即达")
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
            .child(self.render_update_card(cx))
            .child(
                surface_card(cx)
                    .id("about-storage-card")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(section_header("运行模式：", cx))
                            .child(status_badge(info.mode.label(), cx)),
                    )
                    .child(
                        Label::new(format!("数据根目录：{}", info.root_dir.display()))
                            .id("about-data-dir-label")
                            .text_xs()
                            .text_color(muted),
                    )
                    .child(separator())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                primary_button("about-open-data-dir", "打开数据目录", cx)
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
                                tonal_button("about-clear-cache", "清理缓存", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let task = this.controller.clear_rebuildable_cache(cx);
                                        this.set_feedback("正在清理缓存…", false);
                                        cx.spawn(async move |weak, cx| {
                                            let result = task.await;
                                            let _ = weak.update(cx, |this, cx| {
                                                match result {
                                                    Ok(reclaimed) => this.set_feedback(
                                                        format!(
                                                            "缓存已清理，释放 {}",
                                                            format_bytes(reclaimed)
                                                        ),
                                                        false,
                                                    ),
                                                    Err(err) => {
                                                        this.set_feedback(err.to_string(), true)
                                                    }
                                                }
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod root_tests {
    use super::{insert_root, valid_local_root};
    #[test]
    fn roots_are_local_absolute_and_component_deduplicated() {
        for invalid in [r"folder", r"C:relative", r"C:\a\..\b", r"\\server\share"] {
            assert!(!valid_local_root(invalid.as_ref()));
        }
        let mut roots = vec![r"C:\Docs\A".to_owned(), r"C:\Docs2".to_owned()];
        assert!(insert_root(&mut roots, r"C:\docs".to_owned()));
        assert!(!insert_root(&mut roots, r"\\?\C:\DOCS\B".to_owned()));
        assert_eq!(roots, [r"C:\Docs2", r"C:\docs"]);
    }
}
