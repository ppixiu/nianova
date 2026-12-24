//! Software update UI contract and the "About -> 软件更新" card view.

use std::sync::Arc;

use anyhow::Result;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, label::Label, switch::Switch, text::TextView,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::design::{
    ghost_button, outlined_card, primary_button, progress_bar, section_header, separator,
    setting_row, status_badge, surface_card, tonal_button,
};
use crate::format::{format_bytes, format_timestamp};
use crate::settings_window::SettingsView;

/// UI-facing state mirrored from the update subsystem (decoupled from network crates).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateUiState {
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        pub_date: String,
        size_bytes: u64,
        notes_md: String,
        release_url: String,
    },
    IncompatibleAvailable {
        version: String,
        pub_date: String,
        size_bytes: u64,
        reason: String,
        notes_md: String,
        release_url: String,
    },
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    ReadyToInstall {
        version: String,
        pub_date: String,
        notes_md: String,
        release_url: String,
        incompatible: bool,
    },
    Applying {
        version: String,
    },
    Error {
        message: String,
    },
}

/// Read-only snapshot consumed by Settings and Tray views.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateViewSnapshot {
    pub current_version: String,
    pub is_custom_mode: bool,
    pub is_portable_mode: bool,
    pub state: UpdateUiState,
    pub last_checked_ts: Option<i64>,
}

/// Dependency-injected update service allowing UI tests to mock all lifecycle states.
pub trait UpdateService: Send + Sync {
    fn snapshot(&self) -> UpdateViewSnapshot;
    fn check_now(&self);
    fn start_download(&self);
    fn cancel_download(&self);
    fn skip_version(&self, version: &str);
    fn set_auto_download(&self, enabled: bool);
    /// Returns `Ok(true)` when the app should proceed to quit and complete update handoff.
    fn prepare_and_request_apply(&self) -> Result<bool>;
    fn open_gui_installer(&self) -> Result<()>;
    fn open_release_page(&self, url: &str) -> Result<()>;
}

/// Returns `true` when a non-skipped update is available or already downloaded and ready.
pub fn has_pending_update_badge(service: Option<&Arc<dyn UpdateService>>) -> bool {
    let Some(service) = service else {
        return false;
    };
    matches!(
        service.snapshot().state,
        UpdateUiState::Available { .. }
            | UpdateUiState::IncompatibleAvailable { .. }
            | UpdateUiState::ReadyToInstall { .. }
    )
}

fn format_short_date(raw: &str) -> &str {
    raw.split('T').next().unwrap_or(raw)
}

fn state_badge_label(state: &UpdateUiState) -> &'static str {
    match state {
        UpdateUiState::Idle => "稳定版",
        UpdateUiState::Checking => "检查中…",
        UpdateUiState::UpToDate => "已是最新",
        UpdateUiState::Available { .. } => "发现新版本",
        UpdateUiState::IncompatibleAvailable { .. } => "破坏性更新",
        UpdateUiState::Downloading { .. } => "下载中…",
        UpdateUiState::ReadyToInstall { .. } => "已就绪",
        UpdateUiState::Applying { .. } => "准备更新…",
        UpdateUiState::Error { .. } => "检查异常",
    }
}

impl SettingsView {
    pub(crate) fn render_update_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;

        let Some(updater) = self.controller.services().updater.clone() else {
            return div().into_any_element();
        };
        let snap = updater.snapshot();
        let (auto_check, auto_download) = {
            let s = self.controller.services().settings.read();
            (s.update.auto_check, s.update.auto_download)
        };
        let busy = matches!(
            snap.state,
            UpdateUiState::Checking
                | UpdateUiState::Downloading { .. }
                | UpdateUiState::Applying { .. }
        );
        let badge = state_badge_label(&snap.state);
        let last_checked_text = match snap.last_checked_ts {
            Some(ts) => format!("上次检查：{}", format_timestamp(ts)),
            None => "上次检查：尚未检查".to_owned(),
        };

        let mut card = surface_card(cx).id("about-update-card").child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(section_header("软件更新", cx))
                        .child(
                            Label::new(format!("v{}", snap.current_version))
                                .id("about-update-current-version")
                                .text_xs()
                                .text_color(muted),
                        )
                        .child(status_badge(badge, cx)),
                )
                .child(
                    tonal_button("about-update-check-btn", "检查更新", cx)
                        .small()
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(svc) = this.controller.services().updater.as_ref() {
                                svc.check_now();
                                this.set_feedback("正在检查更新…", false);
                            }
                            cx.notify();
                        })),
                ),
        );

        if snap.is_custom_mode {
            card = card.child(
                Label::new(
                    "当前为自定义数据目录模式，仅支持检查更新与打开发布页，不会自动替换程序文件。",
                )
                .id("about-update-custom-hint")
                .text_xs()
                .text_color(muted)
                .whitespace_normal(),
            );
        }

        let is_breaking_view = matches!(
            snap.state,
            UpdateUiState::IncompatibleAvailable { .. }
                | UpdateUiState::ReadyToInstall {
                    incompatible: true,
                    ..
                }
        );
        let notes_open = self.show_update_notes.unwrap_or(is_breaking_view);
        let state_body: Option<AnyElement> = match snap.state.clone() {
            UpdateUiState::Idle | UpdateUiState::Checking | UpdateUiState::UpToDate => None,
            UpdateUiState::Available {
                version,
                pub_date,
                size_bytes,
                notes_md,
                release_url,
            } => {
                let ver_for_skip = version.clone();
                let url_for_open = release_url.clone();
                let mut el = div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        Label::new(format!(
                            "新版本 v{version} · {} · 约 {}",
                            format_short_date(&pub_date),
                            format_bytes(size_bytes)
                        ))
                        .id("about-update-available-meta")
                        .text_sm()
                        .text_color(fg),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .when(!snap.is_custom_mode, |row| {
                                row.child(
                                    primary_button("about-update-download-btn", "立即下载", cx)
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(svc) =
                                                this.controller.services().updater.as_ref()
                                            {
                                                svc.start_download();
                                            }
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                tonal_button(
                                    "about-update-notes-toggle",
                                    if notes_open {
                                        "收起日志"
                                    } else {
                                        "查看更新日志"
                                    },
                                    cx,
                                )
                                .small()
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.show_update_notes = Some(!notes_open);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                ghost_button("about-update-open-release", "打开发布页", cx)
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) =
                                            this.controller.open_update_release_page(&url_for_open)
                                        {
                                            this.set_feedback(err.to_string(), true);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                ghost_button("about-update-skip-btn", "跳过此版本", cx)
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) =
                                            this.controller.skip_update_version(&ver_for_skip, cx)
                                        {
                                            this.set_feedback(err.to_string(), true);
                                        } else {
                                            this.show_update_notes = Some(false);
                                            this.set_feedback(
                                                format!("已跳过版本 v{ver_for_skip}"),
                                                false,
                                            );
                                        }
                                        cx.notify();
                                    })),
                            ),
                    );
                if notes_open {
                    el = el.child(render_notes_box(&notes_md, &version, cx));
                }
                Some(el.into_any_element())
            }
            UpdateUiState::IncompatibleAvailable {
                version,
                pub_date,
                size_bytes,
                reason,
                notes_md,
                release_url,
            } => {
                let url_for_open = release_url.clone();
                let mut el = div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .p_3()
                            .rounded(px(10.0))
                            .bg(danger.opacity(0.08))
                            .border_1()
                            .border_color(danger.opacity(0.28))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                Label::new(format!(
                                    "破坏性更新 v{version}（{} · 约 {}）",
                                    format_short_date(&pub_date),
                                    format_bytes(size_bytes)
                                ))
                                .id("about-update-incompat-title")
                                .text_sm()
                                .text_color(danger),
                            )
                            .child(
                                Label::new(format!(
                                    "{reason}\n请先查看下方更新日志中的破坏性更新说明；安装向导将默认勾选先卸载旧版本（可选保留个人数据）。"
                                ))
                                .id("about-update-incompat-reason")
                                .text_xs()
                                .text_color(fg)
                                .whitespace_normal(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .when(!snap.is_custom_mode, |row| {
                                let label = if snap.is_portable_mode {
                                    "下载更新包"
                                } else {
                                    "下载安装向导"
                                };
                                row.child(
                                    primary_button("about-update-incompat-download", label, cx)
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(svc) =
                                                this.controller.services().updater.as_ref()
                                            {
                                                svc.start_download();
                                            }
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                tonal_button(
                                    "about-update-incompat-notes",
                                    if notes_open {
                                        "收起日志"
                                    } else {
                                        "查看更新日志"
                                    },
                                    cx,
                                )
                                .small()
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.show_update_notes = Some(!notes_open);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                ghost_button("about-update-incompat-release", "打开发布页", cx)
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) =
                                            this.controller.open_update_release_page(&url_for_open)
                                        {
                                            this.set_feedback(err.to_string(), true);
                                        }
                                        cx.notify();
                                    })),
                            ),
                    );
                if notes_open {
                    el = el.child(render_notes_box(&notes_md, &version, cx));
                }
                Some(el.into_any_element())
            }
            UpdateUiState::Downloading {
                version,
                downloaded,
                total,
            } => {
                let pct = if total > 0 {
                    ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
                } else {
                    0.0
                };
                Some(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Label::new(format!(
                                "正在下载 v{version}：{} / {}（{pct:.0}%）",
                                format_bytes(downloaded),
                                format_bytes(total)
                            ))
                            .id("about-update-downloading-label")
                            .text_xs()
                            .text_color(fg),
                        )
                        .child(progress_bar("about-update-progress", pct))
                        .child(
                            div().flex().items_center().gap_2().child(
                                ghost_button("about-update-cancel-btn", "取消下载", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(svc) =
                                            this.controller.services().updater.as_ref()
                                        {
                                            svc.cancel_download();
                                        }
                                        cx.notify();
                                    })),
                            ),
                        )
                        .into_any_element(),
                )
            }
            UpdateUiState::ReadyToInstall {
                version,
                pub_date,
                notes_md,
                release_url,
                incompatible,
            } => {
                let url_for_open = release_url.clone();
                let mut el = div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        Label::new(format!(
                            "v{version}（{}）已下载并通过 SHA-256 校验，{}",
                            format_short_date(&pub_date),
                            if incompatible && snap.is_portable_mode {
                                "点击后将先卸载旧版本程序文件再更新（保留 portable 与 nianova-data）。"
                            } else if incompatible {
                                "检测到破坏性更新，请打开安装向导确认卸载旧版本与保留个人数据选项。"
                            } else {
                                "重启后即可完成更新。"
                            }
                        ))
                        .id("about-update-ready-label")
                        .text_sm()
                        .text_color(fg)
                        .whitespace_normal(),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(if incompatible && !snap.is_portable_mode {
                                primary_button("about-update-open-wizard", "打开安装向导", cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        match this.controller.open_update_gui_installer() {
                                            Ok(()) => {
                                                this.set_feedback("已启动安装向导", false);
                                            }
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                        cx.notify();
                                    }))
                            } else {
                                let label = if incompatible && snap.is_portable_mode {
                                    "卸载旧程序并更新"
                                } else {
                                    "重启并更新"
                                };
                                primary_button("about-update-apply-btn", label, cx)
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        match this.controller.request_apply_update(cx) {
                                            Ok(true) => {}
                                            Ok(false) => {
                                                this.set_feedback(
                                                    "已取消管理员授权，未开始更新",
                                                    true,
                                                );
                                            }
                                            Err(err) => this.set_feedback(err.to_string(), true),
                                        }
                                        cx.notify();
                                    }))
                            })
                            .child(
                                tonal_button(
                                    "about-update-ready-notes",
                                    if notes_open {
                                        "收起日志"
                                    } else {
                                        "查看更新日志"
                                    },
                                    cx,
                                )
                                .small()
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.show_update_notes = Some(!notes_open);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                ghost_button("about-update-ready-release", "打开发布页", cx)
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) =
                                            this.controller.open_update_release_page(&url_for_open)
                                        {
                                            this.set_feedback(err.to_string(), true);
                                        }
                                        cx.notify();
                                    })),
                            ),
                    );
                if notes_open {
                    el = el.child(render_notes_box(&notes_md, &version, cx));
                }
                Some(el.into_any_element())
            }
            UpdateUiState::Applying { version } => Some(
                Label::new(format!("正在准备重启并更新至 v{version}…"))
                    .id("about-update-applying-label")
                    .text_sm()
                    .text_color(fg)
                    .into_any_element(),
            ),
            UpdateUiState::Error { message } => Some(
                div()
                    .w_full()
                    .p_3()
                    .rounded(px(10.0))
                    .bg(danger.opacity(0.08))
                    .border_1()
                    .border_color(danger.opacity(0.28))
                    .child(
                        Label::new(message)
                            .id("about-update-error-msg")
                            .text_xs()
                            .text_color(danger)
                            .whitespace_normal(),
                    )
                    .into_any_element(),
            ),
        };

        if let Some(body) = state_body {
            card = card.child(body);
        }

        card = card
            .child(separator())
            .child(setting_row(
                "about-update-auto-check-row",
                "自动检查更新",
                Some("启动后延迟检查，并每 24 小时检查一次稳定版更新".into()),
                Switch::new("about-update-auto-check")
                    .accessibility_label("自动检查更新")
                    .checked(auto_check)
                    .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                        if let Err(err) =
                            this.controller
                                .set_update_preferences(*checked, auto_download, cx)
                        {
                            this.set_feedback(err.to_string(), true);
                        }
                        cx.notify();
                    })),
                cx,
            ))
            .child(setting_row(
                "about-update-auto-download-row",
                "发现新版本时后台自动下载",
                Some("仅下载稳定版兼容更新，下载校验完成后仍需手动点击重启更新".into()),
                Switch::new("about-update-auto-download")
                    .accessibility_label("发现新版本时后台自动下载")
                    .disabled(snap.is_custom_mode)
                    .checked(auto_download && !snap.is_custom_mode)
                    .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                        if let Err(err) = this
                            .controller
                            .set_update_preferences(auto_check, *checked, cx)
                        {
                            this.set_feedback(err.to_string(), true);
                        }
                        cx.notify();
                    })),
                cx,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Label::new(last_checked_text)
                            .id("about-update-last-checked")
                            .text_xs()
                            .text_color(muted),
                    )
                    .child(
                        Label::new("更新通道：稳定版")
                            .id("about-update-channel")
                            .text_xs()
                            .text_color(muted),
                    ),
            );

        card.into_any_element()
    }
}

fn render_notes_box(notes_md: &str, version: &str, cx: &App) -> AnyElement {
    let text = if notes_md.trim().is_empty() {
        "（本次发布未附带更新说明）"
    } else {
        notes_md
    };
    let id = SharedString::from(format!("about-update-notes-md-{version}"));
    outlined_card(cx)
        .id("about-update-notes-card")
        .p_3()
        .child(TextView::markdown(id, text).selectable(true))
        .into_any_element()
}
