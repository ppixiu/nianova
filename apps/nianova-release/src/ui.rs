//! Two-column developer GUI release console and `--askpass` credential dialog.

use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, Theme, ThemeConfig,
    input::{Input, InputContentType, InputEvent, InputState, Textarea, TextareaState},
    label::Label,
    scroll::ScrollableElement as _,
    select::{Select, SelectEvent, SelectState},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianova_design::{
    DesignPreset, danger_button, ghost_button, init_design_style, outlined_card, primary_button,
    scroll_area, secondary_button, section_header, separator, setting_row, status_badge,
    surface_card, tonal_button,
};

use crate::repo::{
    BumpKind, DEFAULT_GITHUB_REPO_URL, GitRemote, LogLevel, ReleaseRequest, RepoStatus, WorkerMsg,
    bump_version, compute_effective_min_compat, default_remote_index, derive_github_repo_url,
    execute_release, inspect_repo, open_github_url, rollback_release_tag, run_preflight_only,
    validate_release_version, validate_release_version_with_mode,
};

const NIANOVA_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/nianova.png");
const THEME_TEAL_JSON: &str = include_str!("../../../assets/themes/teal.json");

static ICON_IMAGE: OnceLock<Arc<Image>> = OnceLock::new();

fn icon_source() -> ImageSource {
    let img = ICON_IMAGE.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            NIANOVA_ICON_PNG.to_vec(),
        ))
    });
    ImageSource::Image(Arc::clone(img))
}

fn init_theme(cx: &mut App) {
    gpui_kit::init(cx);
    gpui_kit::component::set_locale("zh-CN");
    init_design_style(DesignPreset::Material3, cx);
    if let Ok(cfg) = serde_json::from_str::<ThemeConfig>(THEME_TEAL_JSON) {
        let cfg = Rc::new(cfg);
        Theme::update(cx, |theme| {
            theme.apply_config(&cfg);
            theme.font_size = px(15.0);
        });
    } else {
        Theme::update(cx, |theme| {
            theme.font_size = px(15.0);
        });
    }
}

fn build_remote_labels(remotes: &[GitRemote]) -> Vec<SharedString> {
    if remotes.is_empty() {
        return vec![SharedString::from("未配置远程仓库")];
    }
    remotes
        .iter()
        .map(|r| SharedString::from(r.display_label()))
        .collect()
}

const MAX_LOG_ENTRIES: usize = 300;

struct LogEntry {
    elapsed: String,
    level: LogLevel,
    text: String,
}

fn log_level_tag(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Info => "INFO",
        LogLevel::Step => "STEP",
        LogLevel::Success => "OK",
        LogLevel::Warn => "WARN",
        LogLevel::Error => "ERR",
    }
}

fn format_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    format!(
        "{:02}:{:02}.{}",
        secs / 60,
        secs % 60,
        (d.subsec_millis() / 100) % 10
    )
}

fn pill_badge(label: impl Into<SharedString>, bg: Hsla, fg: Hsla) -> Div {
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .text_xs()
        .text_color(fg)
        .child(label.into())
}

struct ContinuationDefaults {
    version: String,
    breaking_update: bool,
    breaking_reason: String,
    min_compat: String,
    draft_only: bool,
    notes: String,
}

fn continuation_defaults(status: &RepoStatus) -> ContinuationDefaults {
    let default_min_compat = status
        .prev_meta
        .as_ref()
        .and_then(|m| m.min_compatible_version.clone())
        .unwrap_or_default();
    if !status.current_version_tagged {
        if let Some(meta) = status
            .prev_meta
            .as_ref()
            .filter(|m| m.version == status.current_version)
        {
            return ContinuationDefaults {
                version: status.current_version.clone(),
                breaking_update: meta.breaking_update,
                breaking_reason: meta.breaking_reason.clone().unwrap_or_default(),
                min_compat: meta
                    .min_compatible_version
                    .clone()
                    .unwrap_or(default_min_compat),
                draft_only: meta.draft,
                notes: if meta.notes_md.trim().is_empty() {
                    status.commit_notes_draft.clone()
                } else {
                    meta.notes_md.clone()
                },
            };
        }
        return ContinuationDefaults {
            version: status.current_version.clone(),
            breaking_update: false,
            breaking_reason: String::new(),
            min_compat: default_min_compat,
            draft_only: false,
            notes: status.commit_notes_draft.clone(),
        };
    }
    let default_next = bump_version(&status.current_version, BumpKind::Patch)
        .unwrap_or_else(|_| status.current_version.clone());
    ContinuationDefaults {
        version: default_next,
        breaking_update: false,
        breaking_reason: String::new(),
        min_compat: default_min_compat,
        draft_only: false,
        notes: status.commit_notes_draft.clone(),
    }
}

pub struct ReleaseView {
    status: RepoStatus,
    version_input: Entity<InputState>,
    remote_select: Entity<SelectState<Vec<SharedString>>>,
    selected_remote_name: String,
    breaking_update: bool,
    breaking_reason_input: Entity<InputState>,
    min_compat_input: Entity<InputState>,
    notes_input: Entity<TextareaState>,
    rollback_tag_input: Entity<InputState>,
    draft_only: bool,
    push_to_remote: bool,
    run_local_build_check: bool,
    run_preflight_checks: bool,
    allow_non_main: bool,
    delete_remote_on_rollback: bool,
    confirming_release: Option<ReleaseRequest>,
    busy: bool,
    feedback: Option<(String, bool)>,
    logs: Vec<LogEntry>,
    log_started_at: Option<Instant>,
    log_scroll: ScrollHandle,
    log_expanded: bool,
    _remote_sub: Subscription,
}

impl ReleaseView {
    pub fn new(status: RepoStatus, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let defaults = continuation_defaults(&status);
        let initial_tag = status
            .latest_tag
            .clone()
            .unwrap_or_else(|| format!("v{}", status.current_version));

        let default_idx = default_remote_index(&status.remotes);
        let selected_remote_name = status
            .remotes
            .get(default_idx)
            .map(|r| r.name.clone())
            .unwrap_or_default();
        let remote_labels = build_remote_labels(&status.remotes);
        let initial_selected = if status.remotes.is_empty() {
            None
        } else {
            Some(IndexPath::default().row(default_idx))
        };
        let remote_select =
            cx.new(|cx| SelectState::new(remote_labels, initial_selected, window, cx));
        let remote_sub = cx.subscribe(
            &remote_select,
            |this, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(value) = ev;
                if let Some(label) = value
                    && let Some(found) = this
                        .status
                        .remotes
                        .iter()
                        .find(|r| r.display_label() == label.as_ref())
                {
                    this.selected_remote_name = found.name.clone();
                }
                cx.notify();
            },
        );

        let version_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("例如：0.3.0");
            st.set_value(defaults.version, window, cx);
            st
        });
        let breaking_reason_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx)
                .placeholder("说明为何属于破坏性更新（写入 Release Note）");
            if !defaults.breaking_reason.is_empty() {
                st.set_value(defaults.breaking_reason, window, cx);
            }
            st
        });
        let min_compat_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("留空：破坏性更新自动设为新版本");
            if !defaults.min_compat.is_empty() {
                st.set_value(defaults.min_compat, window, cx);
            }
            st
        });
        let notes_input = cx.new(|cx| {
            let mut st =
                TextareaState::new(window, cx).placeholder("填写更新说明（支持 Markdown）");
            st.set_value(defaults.notes, window, cx);
            st
        });
        let rollback_tag_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("例如：v0.3.0");
            st.set_value(initial_tag, window, cx);
            st
        });

        let initial_log = if !status.current_version_tagged {
            format!(
                "就绪：当前版本 v{} 尚未打标签，可直接续发或修改后重发。",
                status.current_version
            )
        } else {
            "就绪：确认版本号、目标远程、破坏性更新标记与更新说明后即可发布。".to_owned()
        };
        let log_scroll = ScrollHandle::new();
        log_scroll.scroll_to_bottom();

        Self {
            status,
            version_input,
            remote_select,
            selected_remote_name,
            breaking_update: defaults.breaking_update,
            breaking_reason_input,
            min_compat_input,
            notes_input,
            rollback_tag_input,
            draft_only: defaults.draft_only,
            push_to_remote: true,
            run_local_build_check: false,
            run_preflight_checks: true,
            allow_non_main: false,
            delete_remote_on_rollback: true,
            confirming_release: None,
            busy: false,
            feedback: None,
            logs: vec![LogEntry {
                elapsed: "--:--.-".into(),
                level: LogLevel::Info,
                text: initial_log,
            }],
            log_started_at: None,
            log_scroll,
            log_expanded: false,
            _remote_sub: remote_sub,
        }
    }

    fn selected_repo_url(&self) -> String {
        self.status
            .remotes
            .iter()
            .find(|r| r.name == self.selected_remote_name)
            .and_then(|r| derive_github_repo_url(&r.push_url))
            .unwrap_or_else(|| DEFAULT_GITHUB_REPO_URL.to_owned())
    }

    fn push_log(&mut self, level: LogLevel, text: String) {
        let elapsed = self
            .log_started_at
            .map(|start| format_elapsed(start.elapsed()))
            .unwrap_or_else(|| "--:--.-".to_owned());
        for line in text
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
        {
            self.logs.push(LogEntry {
                elapsed: elapsed.clone(),
                level,
                text: line.to_owned(),
            });
        }
        if self.logs.len() > MAX_LOG_ENTRIES {
            let drain = self.logs.len() - MAX_LOG_ENTRIES;
            self.logs.drain(0..drain);
        }
        self.log_scroll.scroll_to_bottom();
    }

    fn apply_untagged_continuation_fields(
        &mut self,
        fresh: &RepoStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.version_input.update(cx, |s, cx| {
            s.set_value(fresh.current_version.clone(), window, cx);
        });
        if let Some(meta) = fresh
            .prev_meta
            .as_ref()
            .filter(|m| m.version == fresh.current_version)
        {
            self.breaking_update = meta.breaking_update;
            self.draft_only = meta.draft;
            let reason = meta.breaking_reason.clone().unwrap_or_default();
            self.breaking_reason_input.update(cx, |s, cx| {
                s.set_value(reason, window, cx);
            });
            let min_compat = meta.min_compatible_version.clone().unwrap_or_default();
            self.min_compat_input.update(cx, |s, cx| {
                s.set_value(min_compat, window, cx);
            });
            if !meta.notes_md.trim().is_empty() {
                let notes = meta.notes_md.clone();
                self.notes_input.update(cx, |s, cx| {
                    s.set_value(notes, window, cx);
                });
            }
        }
    }

    fn sync_remote_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let idx = self
            .status
            .remotes
            .iter()
            .position(|r| r.name == self.selected_remote_name)
            .unwrap_or_else(|| default_remote_index(&self.status.remotes));
        self.selected_remote_name = self
            .status
            .remotes
            .get(idx)
            .map(|r| r.name.clone())
            .unwrap_or_default();
        let labels = build_remote_labels(&self.status.remotes);
        let selected = if self.status.remotes.is_empty() {
            None
        } else {
            Some(IndexPath::default().row(idx))
        };
        self.remote_select.update(cx, |s, cx| {
            s.set_items(labels, window, cx);
            s.set_selected_index(selected, window, cx);
        });
    }

    fn refresh_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match inspect_repo(&self.status.repo_root) {
            Ok(fresh) => {
                if !fresh.current_version_tagged {
                    self.apply_untagged_continuation_fields(&fresh, window, cx);
                } else {
                    let draft_ver = self.version_input.read(cx).value().trim().to_owned();
                    if validate_release_version(&fresh.current_version, &draft_ver).is_err()
                        && let Ok(next) = bump_version(&fresh.current_version, BumpKind::Patch)
                    {
                        self.version_input.update(cx, |s, cx| {
                            s.set_value(next, window, cx);
                        });
                    }
                }
                let tag_hint = if fresh.current_version_tagged {
                    format!("当前 v{} 已打标签", fresh.current_version)
                } else {
                    format!("当前 v{} 未打标签（可直接续发）", fresh.current_version)
                };
                let summary = format!(
                    "已刷新仓库状态：分支 {}，{tag_hint}，未提交 {} 项，上个标签 {}，新增 {} 条提交，远程 {} 个",
                    fresh.branch,
                    fresh.dirty_files.len(),
                    fresh.latest_tag.as_deref().unwrap_or("无"),
                    fresh.commit_count,
                    fresh.remotes.len()
                );
                self.status = fresh;
                self.sync_remote_select(window, cx);
                self.push_log(LogLevel::Info, summary.clone());
                self.feedback = Some((summary, false));
            }
            Err(err) => {
                let msg = format!("刷新仓库状态失败：{err:#}");
                self.push_log(LogLevel::Error, msg.clone());
                self.feedback = Some((msg, true));
            }
        }
        self.log_scroll.scroll_to_bottom();
        cx.notify();
    }

    fn apply_bump(&mut self, kind: BumpKind, window: &mut Window, cx: &mut Context<Self>) {
        match bump_version(&self.status.current_version, kind) {
            Ok(next) => {
                self.version_input.update(cx, |s, cx| {
                    s.set_value(next, window, cx);
                });
                self.feedback = None;
            }
            Err(err) => {
                self.feedback = Some((format!("{err:#}"), true));
            }
        }
        cx.notify();
    }

    fn prepare_confirmation(&mut self, cx: &mut Context<Self>) {
        let new_version = self.version_input.read(cx).value().trim().to_owned();
        let allow_untagged = !self.status.current_version_tagged;
        let next_ver = match validate_release_version_with_mode(
            &self.status.current_version,
            &new_version,
            allow_untagged,
        ) {
            Ok(v) => v,
            Err(err) => {
                self.feedback = Some((format!("{err:#}"), true));
                cx.notify();
                return;
            }
        };
        if self.push_to_remote && self.selected_remote_name.trim().is_empty() {
            self.feedback = Some(("请先选择目标远程仓库".into(), true));
            cx.notify();
            return;
        }
        let explicit_min = self.min_compat_input.read(cx).value().trim().to_owned();
        let prev_min = self
            .status
            .prev_meta
            .as_ref()
            .and_then(|m| m.min_compatible_version.as_deref());
        let min_compatible_version = match compute_effective_min_compat(
            &next_ver.to_string(),
            self.breaking_update,
            &explicit_min,
            prev_min,
        ) {
            Ok(v) => v,
            Err(err) => {
                self.feedback = Some((format!("{err:#}"), true));
                cx.notify();
                return;
            }
        };
        let breaking_reason = self
            .breaking_reason_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let notes_md = self.notes_input.read(cx).value().to_string();

        self.confirming_release = Some(ReleaseRequest {
            repo_root: self.status.repo_root.clone(),
            current_version: self.status.current_version.clone(),
            new_version: next_ver.to_string(),
            remote_name: self.selected_remote_name.clone(),
            breaking_update: self.breaking_update,
            breaking_reason,
            min_compatible_version,
            draft_only: self.draft_only,
            notes_md,
            push_to_remote: self.push_to_remote,
            run_local_build_check: self.run_local_build_check,
            allow_non_main: self.allow_non_main,
            allow_current_untagged: allow_untagged,
            run_preflight_checks: self.run_preflight_checks,
        });
        self.feedback = None;
        cx.notify();
    }

    fn spawn_worker(
        &mut self,
        start_label: String,
        rx: async_channel::Receiver<WorkerMsg>,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.confirming_release = None;
        self.log_started_at = Some(Instant::now());
        self.push_log(LogLevel::Step, start_label);
        cx.spawn(async move |weak, cx| {
            while let Ok(msg) = rx.recv().await {
                let keep_going = weak
                    .update(cx, |this, cx| match msg {
                        WorkerMsg::Log(level, line) => {
                            this.push_log(level, line);
                            cx.notify();
                            true
                        }
                        WorkerMsg::Done(done_msg) => {
                            this.busy = false;
                            this.push_log(LogLevel::Success, format!("完成：{done_msg}"));
                            this.log_started_at = None;
                            this.feedback = Some((done_msg, false));
                            match inspect_repo(&this.status.repo_root) {
                                Ok(fresh) => this.status = fresh,
                                Err(err) => this
                                    .push_log(LogLevel::Warn, format!("刷新仓库状态失败：{err:#}")),
                            }
                            cx.notify();
                            false
                        }
                        WorkerMsg::Failed(err_msg) => {
                            this.busy = false;
                            this.push_log(LogLevel::Error, format!("失败：{err_msg}"));
                            this.log_started_at = None;
                            this.feedback = Some((err_msg, true));
                            match inspect_repo(&this.status.repo_root) {
                                Ok(fresh) => this.status = fresh,
                                Err(err) => this
                                    .push_log(LogLevel::Warn, format!("刷新仓库状态失败：{err:#}")),
                            }
                            cx.notify();
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn run_confirmed_release(&mut self, req: ReleaseRequest, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::unbounded();
        let label = if req.new_version == req.current_version {
            format!(
                "开始续发 v{}（复用当前未打标版本，目标 {}）…",
                req.new_version, req.remote_name
            )
        } else {
            format!(
                "开始执行发布：v{} → v{}（远程 {}）…",
                req.current_version, req.new_version, req.remote_name
            )
        };
        self.spawn_worker(label, rx, cx);
        std::thread::Builder::new()
            .name("nianova-release-worker".into())
            .spawn(move || execute_release(req, &tx))
            .ok();
    }

    fn run_preflight(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let root = self.status.repo_root.clone();
        let (tx, rx) = async_channel::unbounded();
        self.spawn_worker(
            "手动触发门禁预检（cargo fmt --all -- --check + cargo clippy -D warnings）…".into(),
            rx,
            cx,
        );
        std::thread::Builder::new()
            .name("nianova-release-preflight".into())
            .spawn(move || run_preflight_only(&root, &tx))
            .ok();
    }

    fn copy_logs(&mut self, cx: &mut Context<Self>) {
        if self.logs.is_empty() {
            self.feedback = Some(("暂无执行日志可复制".into(), false));
            cx.notify();
            return;
        }
        let plain_text = self
            .logs
            .iter()
            .map(|entry| {
                format!(
                    "{} [{}] {}",
                    entry.elapsed,
                    log_level_tag(entry.level),
                    entry.text
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(plain_text));
        self.feedback = Some((
            format!("已复制 {} 条执行日志到剪贴板", self.logs.len()),
            false,
        ));
        cx.notify();
    }

    fn run_rollback(&mut self, cx: &mut Context<Self>) {
        let tag = self.rollback_tag_input.read(cx).value().trim().to_owned();
        let delete_remote = self.delete_remote_on_rollback;
        let remote_name = self.selected_remote_name.clone();
        let root = self.status.repo_root.clone();
        let (tx, rx) = async_channel::unbounded();
        let label =
            format!("开始撤回标签 {tag}（remote={remote_name}, delete_remote={delete_remote}）…");
        self.spawn_worker(label, rx, cx);
        std::thread::Builder::new()
            .name("nianova-release-rollback".into())
            .spawn(move || rollback_release_tag(&root, &remote_name, &tag, delete_remote, &tx))
            .ok();
    }
}

impl Render for ReleaseView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let surface = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let primary = theme.primary;
        let danger = theme.danger;

        let dirty_count = self.status.dirty_files.len();
        let branch_ok = self.status.branch == "main";
        let repo_url = self.selected_repo_url();
        let actions_url = format!("{repo_url}/actions");
        let releases_url = format!("{repo_url}/releases");
        let draft_ver = self.version_input.read(cx).value().trim().to_owned();
        let cta_label = if draft_ver.is_empty() {
            "准备发布".to_owned()
        } else {
            format!("准备发布 v{draft_ver}")
        };

        let header = div()
            .w_full()
            .px_5()
            .py_3()
            .bg(surface)
            .border_b_1()
            .border_color(border)
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .min_w_0()
                    .child(
                        img(icon_source())
                            .w(px(28.0))
                            .h(px(28.0))
                            .object_fit(ObjectFit::Contain),
                    )
                    .child(
                        Label::new("Nianova 发布工具")
                            .id("rel-header-title")
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg),
                    )
                    .child(status_badge(
                        format!("v{}", self.status.current_version),
                        cx,
                    ))
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(if branch_ok {
                                primary.opacity(0.12)
                            } else {
                                danger.opacity(0.12)
                            })
                            .child(
                                Label::new(format!("分支 {}", self.status.branch))
                                    .id("rel-header-branch")
                                    .text_xs()
                                    .text_color(if branch_ok { primary } else { danger }),
                            ),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(if dirty_count == 0 {
                                primary.opacity(0.10)
                            } else {
                                danger.opacity(0.12)
                            })
                            .child(
                                Label::new(if dirty_count == 0 {
                                    "工作区干净".to_owned()
                                } else {
                                    format!("{dirty_count} 个未提交改动")
                                })
                                .id("rel-header-dirty")
                                .text_xs()
                                .text_color(if dirty_count == 0 { fg } else { danger }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(
                        ghost_button("rel-open-actions", "Actions", cx)
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) = open_github_url(&actions_url) {
                                    this.feedback = Some((format!("{err:#}"), true));
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        ghost_button("rel-open-releases", "Releases", cx)
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) = open_github_url(&releases_url) {
                                    this.feedback = Some((format!("{err:#}"), true));
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        tonal_button("rel-refresh", "刷新", cx)
                            .small()
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.refresh_status(window, cx)),
                            ),
                    ),
            );

        let prev_min_hint = self
            .status
            .prev_meta
            .as_ref()
            .and_then(|m| m.min_compatible_version.as_deref())
            .map(|v| format!("上一版最低兼容版本为 v{v}；留空将自动继承，避免跳版本用户漏卸载。"))
            .unwrap_or_else(|| "留空时：普通更新不设下限；破坏性更新自动抬升为当前新版本。".into());

        // Left column: primary release authoring cards
        let version_buttons = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(170.0))
                    .child(Input::new(&self.version_input).small().disabled(self.busy)),
            )
            .child(
                tonal_button("rel-bump-patch", "+Patch", cx)
                    .small()
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.apply_bump(BumpKind::Patch, window, cx)
                    })),
            )
            .child(
                tonal_button("rel-bump-minor", "+Minor", cx)
                    .small()
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.apply_bump(BumpKind::Minor, window, cx)
                    })),
            )
            .child(
                tonal_button("rel-bump-major", "+Major", cx)
                    .small()
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.apply_bump(BumpKind::Major, window, cx)
                    })),
            )
            .when(!self.status.current_version_tagged, |el| {
                el.child(
                    tonal_button("rel-bump-current", "当前版本", cx)
                        .small()
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let cur = this.status.current_version.clone();
                            this.version_input.update(cx, |s, cx| {
                                s.set_value(cur, window, cx);
                            });
                            this.feedback = None;
                            cx.notify();
                        })),
                )
            });

        let mut version_field = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                Label::new("新版本号（稳定版 MAJOR.MINOR.PATCH）")
                    .id("rel-version-field-label")
                    .text_xs()
                    .text_color(muted),
            )
            .child(version_buttons);
        if !self.status.current_version_tagged {
            version_field = version_field.child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(pill_badge(
                        format!("v{} 未打标，可直接续发", self.status.current_version),
                        theme.warning.opacity(0.14),
                        theme.warning,
                    ))
                    .child(
                        Label::new("若发布文件无新改动，将跳过重复提交直接基于当前 HEAD 打标")
                            .id("rel-untagged-hint")
                            .text_xs()
                            .text_color(muted)
                            .whitespace_normal(),
                    ),
            );
        }

        let target_card = surface_card(cx)
            .id("rel-target-card")
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_header("版本与目标远程", cx))
                    .child(
                        Label::new(format!(
                            "上个标签：{} · 新增 {} 条提交",
                            self.status.latest_tag.as_deref().unwrap_or("无"),
                            self.status.commit_count
                        ))
                        .id("rel-prev-tag-meta")
                        .text_xs()
                        .text_color(muted),
                    ),
            )
            .child(version_field)
            .child(separator())
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new("目标远程仓库")
                                    .id("rel-remote-field-label")
                                    .text_xs()
                                    .text_color(muted),
                            )
                            .child(
                                Label::new(format!("共 {} 个远程", self.status.remotes.len()))
                                    .id("rel-remote-count-label")
                                    .text_xs()
                                    .text_color(muted),
                            ),
                    )
                    .child(
                        div().w_full().child(
                            Select::new(&self.remote_select)
                                .id("rel-remote-select")
                                .small()
                                .disabled(self.busy || self.status.remotes.is_empty()),
                        ),
                    ),
            );

        let breaking_card = surface_card(cx)
            .id("rel-breaking-card")
            .child(setting_row(
                "rel-breaking-row",
                "标记为破坏性更新",
                Some("会在 Release Note 和 App 更新日志中醒目区分；安装器默认勾选先卸载旧版并可选保留个人数据".into()),
                Switch::new("rel-breaking-switch")
                    .checked(self.breaking_update)
                    .disabled(self.busy)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.breaking_update = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .when(self.breaking_update, |el| {
                el.child(
                    div()
                        .w_full()
                        .p_3()
                        .rounded(px(10.0))
                        .bg(danger.opacity(0.08))
                        .border_1()
                        .border_color(danger.opacity(0.28))
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            Label::new("破坏性更新说明（写入 Release Note 与 latest.json）")
                                .id("rel-breaking-reason-label")
                                .text_xs()
                                .text_color(danger),
                        )
                        .child(
                            Input::new(&self.breaking_reason_input)
                                .small()
                                .disabled(self.busy),
                        ),
                )
            })
            .child(separator())
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new("最低兼容版本")
                                    .id("rel-min-compat-label")
                                    .text_xs()
                                    .text_color(fg),
                            )
                            .child(
                                div().w(px(190.0)).child(
                                    Input::new(&self.min_compat_input)
                                        .small()
                                        .disabled(self.busy),
                                ),
                            ),
                    )
                    .child(
                        Label::new(prev_min_hint)
                            .id("rel-min-compat-hint")
                            .text_xs()
                            .text_color(muted)
                            .whitespace_normal(),
                    ),
            );

        let notes_card = surface_card(cx)
            .id("rel-notes-card")
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_header("更新说明（Release Notes）", cx))
                    .child(
                        ghost_button("rel-refill-notes", "重新填入提交记录", cx)
                            .small()
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let draft = this.status.commit_notes_draft.clone();
                                this.notes_input.update(cx, |s, cx| {
                                    s.set_value(draft, window, cx);
                                });
                                cx.notify();
                            })),
                    ),
            )
            .child(
                Textarea::new(&self.notes_input)
                    .h(px(210.0))
                    .disabled(self.busy),
            );

        // Right column: control rail, live log console, rollback
        let publish_card = surface_card(cx)
            .id("rel-publish-card")
            .child(section_header("发布控制", cx))
            .child(setting_row(
                "rel-draft-row",
                "仅创建 Draft Release",
                Some("关闭时：校验全部 4 个产物后自动 Publish".into()),
                Switch::new("rel-draft-switch")
                    .checked(self.draft_only)
                    .disabled(self.busy)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.draft_only = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .child(setting_row(
                "rel-push-row",
                "提交打标后推送远程",
                Some("需密码或 SSH 口令时将弹窗提示（不保存密码）".into()),
                Switch::new("rel-push-switch")
                    .checked(self.push_to_remote)
                    .disabled(self.busy)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.push_to_remote = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .child(setting_row(
                "rel-local-build-row",
                "提交前本地打包校验",
                Some("运行 build-release.ps1 -Offline".into()),
                Switch::new("rel-local-build-switch")
                    .checked(self.run_local_build_check)
                    .disabled(self.busy)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.run_local_build_check = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .child(setting_row(
                "rel-preflight-row",
                "发布前门禁检查（fmt + clippy）",
                Some("与 CI 对齐：cargo fmt --check 与 clippy -D warnings，失败零改动中止".into()),
                Switch::new("rel-preflight-switch")
                    .checked(self.run_preflight_checks)
                    .disabled(self.busy)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.run_preflight_checks = *checked;
                        cx.notify();
                    })),
                cx,
            ))
            .when(!branch_ok, |el| {
                el.child(setting_row(
                    "rel-non-main-row",
                    "允许从非 main 分支发布",
                    Some(format!("当前为 {}", self.status.branch).into()),
                    Switch::new("rel-non-main-switch")
                        .checked(self.allow_non_main)
                        .disabled(self.busy)
                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                            this.allow_non_main = *checked;
                            cx.notify();
                        })),
                    cx,
                ))
            })
            .child(
                tonal_button("rel-preflight-btn", "门禁预检（只读，不修改文件）", cx)
                    .w_full()
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.run_preflight(cx))),
            )
            .child(
                primary_button("rel-submit-btn", cta_label, cx)
                    .w_full()
                    .disabled(self.busy || self.confirming_release.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.prepare_confirmation(cx))),
            )
            .when_some(self.confirming_release.clone(), |el, req| {
                let version_mode = if req.new_version == req.current_version {
                    format!("复用当前版本 v{} 续发（当前版本未打标）", req.current_version)
                } else {
                    format!("升级版本：v{} → v{}", req.current_version, req.new_version)
                };
                let summary = format!(
                    "版本：v{}\n版本号模式：{}\n远程：{}\n破坏性更新：{}\n最低兼容版本：{}\n发布模式：{}\n门禁预检（fmt + clippy）：{}\n推送远程：{}",
                    req.new_version,
                    version_mode,
                    if req.remote_name.is_empty() {
                        "未选择"
                    } else {
                        &req.remote_name
                    },
                    if req.breaking_update { "是" } else { "否" },
                    req.min_compatible_version.as_deref().unwrap_or("无"),
                    if req.draft_only {
                        "仅 Draft"
                    } else {
                        "校验后自动 Publish"
                    },
                    if req.run_preflight_checks {
                        "开启"
                    } else {
                        "关闭"
                    },
                    if req.push_to_remote { "是" } else { "仅本地" },
                );
                el.child(
                    outlined_card(cx)
                        .id("rel-confirm-card")
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Label::new(summary)
                                .id("rel-confirm-summary")
                                .text_xs()
                                .text_color(fg)
                                .whitespace_normal(),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    primary_button("rel-confirm-go", "确认执行", cx)
                                        .small()
                                        .flex_1()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.run_confirmed_release(req.clone(), cx);
                                        })),
                                )
                                .child(
                                    secondary_button("rel-confirm-cancel", "取消", cx)
                                        .small()
                                        .flex_1()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirming_release = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            });

        let log_height = if self.log_expanded { 420.0 } else { 240.0 };
        let success_color = theme.success;
        let warning_color = theme.warning;
        let mono_font = theme.mono_font_family.clone();

        let log_body = if self.logs.is_empty() {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .text_center()
                        .whitespace_normal()
                        .child("暂无执行日志。点击「门禁预检」或开始发布后将在此实时显示输出。"),
                )
                .into_any_element()
        } else {
            div()
                .id("rel-log-scroll")
                .size_full()
                .pr_1p5()
                .flex()
                .flex_col()
                .gap_0p5()
                .overflow_y_scroll()
                .track_scroll(&self.log_scroll)
                .vertical_scrollbar(&self.log_scroll)
                .children(self.logs.iter().enumerate().map(|(i, entry)| {
                    let level_color = match entry.level {
                        LogLevel::Info => muted,
                        LogLevel::Step => primary,
                        LogLevel::Success => success_color,
                        LogLevel::Warn => warning_color,
                        LogLevel::Error => danger,
                    };
                    let text_color = if entry.level == LogLevel::Error {
                        danger
                    } else {
                        fg
                    };
                    div()
                        .id(("rel-log-entry", i))
                        .w_full()
                        .flex()
                        .items_start()
                        .gap_1p5()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.0))
                        .when(entry.level == LogLevel::Error, |el| {
                            el.bg(danger.opacity(0.10))
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .w(px(50.0))
                                .text_xs()
                                .text_color(muted.opacity(0.8))
                                .child(entry.elapsed.clone()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .w(px(34.0))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(level_color)
                                .child(log_level_tag(entry.level)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(text_color)
                                .whitespace_normal()
                                .child(entry.text.clone()),
                        )
                }))
                .into_any_element()
        };

        let log_card = surface_card(cx)
            .id("rel-log-card")
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .flex_shrink_0()
                            .child(section_header("执行日志", cx))
                            .child(pill_badge(
                                format!("{} 条", self.logs.len()),
                                primary.opacity(0.12),
                                primary,
                            ))
                            .when(self.busy, |el| {
                                el.child(pill_badge(
                                    "执行中…",
                                    warning_color.opacity(0.16),
                                    warning_color,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                ghost_button("rel-log-copy", "复制", cx)
                                    .small()
                                    .disabled(self.logs.is_empty())
                                    .on_click(cx.listener(|this, _, _, cx| this.copy_logs(cx))),
                            )
                            .child(
                                ghost_button(
                                    "rel-log-toggle-height",
                                    if self.log_expanded {
                                        "收起"
                                    } else {
                                        "展开"
                                    },
                                    cx,
                                )
                                .small()
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.log_expanded = !this.log_expanded;
                                        this.log_scroll.scroll_to_bottom();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                ghost_button("rel-log-clear", "清空", cx)
                                    .small()
                                    .disabled(self.logs.is_empty())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.logs.clear();
                                        this.log_started_at = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(log_height))
                    .p_2p5()
                    .rounded(px(8.0))
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .overflow_hidden()
                    .font_family(mono_font)
                    .child(div().relative().size_full().child(log_body)),
            );

        let rollback_card = surface_card(cx)
            .id("rel-rollback-card")
            .child(section_header("撤回未发布标签", cx))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.rollback_tag_input)
                                .small()
                                .disabled(self.busy),
                        ),
                    )
                    .child(
                        danger_button("rel-rollback-btn", "撤回", cx)
                            .small()
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.run_rollback(cx))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Label::new("同时删除所选远程标签")
                            .id("rel-rollback-remote-label")
                            .text_xs()
                            .text_color(muted),
                    )
                    .child(
                        Switch::new("rel-rollback-remote")
                            .checked(self.delete_remote_on_rollback)
                            .disabled(self.busy)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.delete_remote_on_rollback = *checked;
                                cx.notify();
                            })),
                    ),
            );

        div()
            .id("release-root")
            .size_full()
            .bg(bg)
            .flex()
            .flex_col()
            .child(header)
            .when_some(self.feedback.clone(), |el, (msg, is_err)| {
                el.child(
                    div()
                        .w_full()
                        .px_5()
                        .py_2()
                        .border_b_1()
                        .border_color(if is_err {
                            danger.opacity(0.25)
                        } else {
                            primary.opacity(0.25)
                        })
                        .bg(if is_err {
                            danger.opacity(0.08)
                        } else {
                            primary.opacity(0.08)
                        })
                        .child(
                            Label::new(msg)
                                .id("rel-feedback-banner")
                                .text_xs()
                                .text_color(if is_err { danger } else { fg })
                                .whitespace_normal(),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_4()
                    .flex()
                    .flex_row()
                    .gap_4()
                    .child(
                        div().flex_1().min_w_0().h_full().child(
                            scroll_area("rel-left-scroll").size_full().pr_1().child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_3p5()
                                    .child(target_card)
                                    .child(breaking_card)
                                    .child(notes_card),
                            ),
                        ),
                    )
                    .child(
                        div().w(px(400.0)).flex_shrink_0().h_full().child(
                            scroll_area("rel-right-scroll").size_full().child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_3p5()
                                    .child(publish_card)
                                    .child(log_card)
                                    .child(rollback_card),
                            ),
                        ),
                    ),
            )
    }
}

pub struct AskpassReply {
    pub prompt: String,
    pub secret: String,
    pub remember: bool,
}

struct AskpassView {
    prompt: String,
    can_remember: bool,
    is_retry: bool,
    remember: bool,
    finished: bool,
    input: Entity<InputState>,
    result_slot: Arc<std::sync::Mutex<Option<AskpassReply>>>,
    _input_sub: Subscription,
}

impl AskpassView {
    fn new(
        prompt: String,
        can_remember: bool,
        is_retry: bool,
        result_slot: Arc<std::sync::Mutex<Option<AskpassReply>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("请输入密码 / 密钥口令")
                .masked(true)
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        // `InputState` handles Enter internally and emits `PressEnter`, so subscribe directly.
        let input_sub = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                this.submit(cx);
            }
        });
        Self {
            prompt,
            can_remember,
            is_retry,
            remember: can_remember,
            finished: false,
            input,
            result_slot,
            _input_sub: input_sub,
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let secret = self.input.read(cx).value().to_string();
        if let Ok(mut guard) = self.result_slot.lock() {
            *guard = Some(AskpassReply {
                prompt: self.prompt.clone(),
                secret,
                remember: self.can_remember && self.remember,
            });
        }
        cx.quit();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Ok(mut guard) = self.result_slot.lock() {
            *guard = None;
        }
        cx.quit();
    }
}

impl Render for AskpassView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;

        div()
            .id("askpass-root")
            .size_full()
            .p_5()
            .bg(theme.background)
            .flex()
            .flex_col()
            .justify_between()
            .gap_3()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key.eq_ignore_ascii_case("enter") {
                    this.submit(cx);
                } else if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.cancel(cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section_header("远程仓库认证", cx))
                    .when(self.is_retry, |el| {
                        el.child(
                            Label::new("上次密码未通过验证，请重新输入。")
                                .id("askpass-retry-hint")
                                .text_xs()
                                .text_color(danger),
                        )
                    })
                    .child(
                        Label::new(self.prompt.clone())
                            .id("askpass-prompt")
                            .text_xs()
                            .text_color(fg)
                            .whitespace_normal(),
                    )
                    .child(
                        Input::new(&self.input)
                            .content_type(InputContentType::Password)
                            .mask_toggle(),
                    )
                    .when(self.can_remember, |el| {
                        el.child(
                            div()
                                .w_full()
                                .pt_1()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    Label::new("本次发布过程记住此密码")
                                        .id("askpass-remember-label")
                                        .text_xs()
                                        .text_color(fg),
                                )
                                .child(
                                    Switch::new("askpass-remember")
                                        .checked(self.remember)
                                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                            this.remember = *checked;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .child(
                        Label::new(if self.can_remember {
                            "仅暂存于本次发布内存，结束后自动清除，不写入磁盘或日志。"
                        } else {
                            "输入内容仅本次传给 Git/SSH，不会写入磁盘或日志。"
                        })
                        .id("askpass-privacy-note")
                        .text_xs()
                        .text_color(muted),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        secondary_button("askpass-cancel", "取消", cx)
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .child(
                        primary_button("askpass-ok", "确认", cx)
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}

pub fn run_askpass_gui(prompt: String, can_remember: bool, is_retry: bool) -> Option<AskpassReply> {
    let result_slot = Arc::new(std::sync::Mutex::new(None));
    let slot_cb = Arc::clone(&result_slot);
    let height = if can_remember {
        if is_retry { 295.0 } else { 270.0 }
    } else if is_retry {
        250.0
    } else {
        225.0
    };
    gpui_kit::application().run(move |cx| {
        init_theme(cx);
        let bounds = Bounds::centered(None, size(px(460.0), px(height)), cx);
        let handle = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(380.0), px(height - 20.0))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Nianova 发布工具 · 认证".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| AskpassView::new(prompt, can_remember, is_retry, slot_cb, window, cx))
            },
        );
        handle.detach();
    });
    result_slot.lock().ok().and_then(|mut g| g.take())
}

pub fn run_release_gui(status: RepoStatus, smoke_test: bool) {
    gpui_kit::application().run(move |cx| {
        init_theme(cx);
        let bounds = Bounds::centered(None, size(px(1060.0), px(780.0)), cx);
        let handle = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(920.0), px(640.0))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Nianova 发布工具".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| ReleaseView::new(status, window, cx)),
        );
        if smoke_test {
            cx.spawn(async move |cx| {
                let opened = handle.await;
                if opened.is_ok() {
                    cx.background_executor()
                        .timer(Duration::from_millis(400))
                        .await;
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        } else {
            handle.detach();
        }
    });
}
