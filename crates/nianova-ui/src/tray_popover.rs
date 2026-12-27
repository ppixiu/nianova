//! Frameless tray popover view matching the Material 3 custom panel spec.

use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, label::Label, switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianova_ext_sdk::TrayEntryContribution;
use nianova_platform::{PhysRect, PlatformWindow, PlatformWindowShim as _, WindowCornerStyle};
use nianova_ui_sdk::is_hiding_windows_for_desktop_capture;

use crate::assets::nianova_mascot_source;
use crate::design::{
    MOTION_FAST, MOTION_PULSE, danger_button, design_tokens, plugin_icon, primary_button,
};
use crate::runtime::{SearchMode, SettingsTab, UiController};

/// Matches `.tray-panel { width: 368px; }` in the custom tray panel spec.
pub const POPOVER_WIDTH_DP: f32 = 368.0;
pub const POPOVER_HEIGHT_DP: f32 = 336.0;
const GRID_ROW_HEIGHT_DP: f32 = 56.0;
const MAX_GRID_ROWS: usize = 3;
const BLUR_GRACE_PERIOD: Duration = Duration::from_millis(150);

/// Computes tray popover height in logical dp for `official_entry_count` active official entries
/// arranged in the 2-column quick-action grid alongside Quick Search and Full Search.
pub fn compute_tray_popover_height(official_entry_count: usize) -> f32 {
    let total_entries = 2 + official_entry_count;
    let rows = total_entries.div_ceil(2).clamp(1, MAX_GRID_ROWS);
    let extra_rows = rows.saturating_sub(1);
    POPOVER_HEIGHT_DP + (extra_rows as f32 * GRID_ROW_HEIGHT_DP)
}

fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        let remaining = s.len() - idx;
        if idx > 0 && remaining.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[derive(Clone)]
struct ResolvedTrayEntry {
    entry: TrayEntryContribution,
    icon_key: Option<String>,
}

enum TrayGridAction {
    Search(SearchMode),
    Command(String),
}

struct TrayGridTile {
    id: String,
    label: String,
    icon_key: Option<String>,
    action: TrayGridAction,
}

/// Custom frameless tray popover with mascot status header, 2-column entry grid,
/// inline switches, and Settings / Quit footer buttons.
pub struct TrayPopoverView {
    controller: UiController,
    focus_handle: FocusHandle,
    rounded_corners: bool,
    official_entries: Vec<ResolvedTrayEntry>,
    closing_by_action: bool,
    status_error: Option<String>,
    _activation_sub: Subscription,
}

fn read_official_tray_entries(controller: &UiController) -> Vec<ResolvedTrayEntry> {
    let mgr = controller.services().ext_manager.read();
    mgr.official_tray_entries()
        .into_iter()
        .map(|entry| {
            let icon_key = mgr.icon_key_for_command(&entry.command_id);
            ResolvedTrayEntry { entry, icon_key }
        })
        .collect()
}

impl TrayPopoverView {
    pub fn new(
        controller: UiController,
        icon_rect: Option<PhysRect>,
        target_phys: PhysRect,
        allow_blur_close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let opened_at = Instant::now();
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let focus_for_frame = focus_handle.clone();
        window.on_next_frame(move |window, cx| {
            focus_for_frame.focus(window, cx);
        });

        let rounded_corners = PlatformWindow::extract_hwnd(window)
            .is_some_and(|h| PlatformWindow::set_window_corner_style(h, WindowCornerStyle::Round));
        if let Some(hwnd) = PlatformWindow::extract_hwnd(window) {
            PlatformWindow::set_window_icon_from_exe(hwnd);
            let (topmost, toolwindow) = PlatformWindow::read_ex_style_flags(hwnd);
            let dpi = PlatformWindow::dpi_for_window(hwnd);
            let actual = PlatformWindow::get_window_rect_phys(hwnd);
            let win_handle = window.window_handle();
            let focus_for_fg = focus_handle.clone();
            tracing::debug!(
                hwnd = format_args!("0x{hwnd:x}"),
                topmost,
                toolwindow,
                dpi,
                ?icon_rect,
                ?actual,
                "TrayPopover created"
            );
            // Defer Win32 exact positioning and focus outside GPUI's App borrow so mixed-DPI
            // WM_DPICHANGED scaling cannot distort size or position.
            cx.spawn(async move |_, cx| {
                let _ = PlatformWindow::set_window_bounds_phys_exact(hwnd, target_phys, true);
                let fg_ok = PlatformWindow::force_foreground(hwnd);
                tracing::debug!(
                    hwnd = format_args!("0x{hwnd:x}"),
                    fg_ok,
                    ?target_phys,
                    "TrayPopover deferred positioning and force_foreground"
                );
                let _ = win_handle.update(cx, |_, window, cx| {
                    focus_for_fg.focus(window, cx);
                });
            })
            .detach();
        }

        let close_controller = controller.clone();
        window.on_window_should_close(cx, move |_, _| {
            close_controller.on_popover_closed(None);
            true
        });
        let ctrl_for_sub = controller.clone();
        let activation_sub = cx.observe_window_activation(window, move |this, window, cx| {
            if !window.is_window_active() && !is_hiding_windows_for_desktop_capture(cx) {
                if this.closing_by_action {
                    return;
                }
                if opened_at.elapsed() < BLUR_GRACE_PERIOD {
                    return;
                }
                if allow_blur_close {
                    ctrl_for_sub.on_popover_closed(Some(Instant::now()));
                    window.remove_window();
                }
            }
        });

        let official_entries = read_official_tray_entries(&controller);

        Self {
            controller,
            focus_handle,
            rounded_corners,
            official_entries,
            closing_by_action: false,
            status_error: None,
            _activation_sub: activation_sub,
        }
    }

    pub fn refresh_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.official_entries = read_official_tray_entries(&self.controller);
        cx.notify();
    }

    pub fn refresh_index_status(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    pub fn refresh_update_state(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    fn close_without_blur(&mut self, window: &mut Window) {
        self.closing_by_action = true;
        self.controller.on_popover_closed(None);
        window.remove_window();
    }

    fn build_grid_tiles(&self) -> Vec<TrayGridTile> {
        let mut tiles = Vec::with_capacity(2 + self.official_entries.len());
        tiles.push(TrayGridTile {
            id: "tray-entry-quick".to_owned(),
            label: "快搜".to_owned(),
            icon_key: Some("search".to_owned()),
            action: TrayGridAction::Search(SearchMode::Quick),
        });
        tiles.push(TrayGridTile {
            id: "tray-entry-full".to_owned(),
            label: "完整搜索".to_owned(),
            icon_key: Some("layers".to_owned()),
            action: TrayGridAction::Search(SearchMode::Full),
        });
        for (idx, resolved) in self.official_entries.iter().enumerate() {
            tiles.push(TrayGridTile {
                id: format!("tray-entry-official-{idx}"),
                label: resolved.entry.label.clone(),
                icon_key: resolved.icon_key.clone(),
                action: TrayGridAction::Command(resolved.entry.command_id.clone()),
            });
        }
        tiles
    }

    fn render_grid_tile(&self, tile: TrayGridTile, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let tokens = design_tokens(cx);
        let surface = theme.secondary;
        let surface_hover = theme.secondary_hover;
        let fg = theme.foreground;
        let primary = theme.primary;

        let card_id = SharedString::from(tile.id.clone());
        let label_id = SharedString::from(format!("{}-label", tile.id));
        let action = tile.action;

        div()
            .id(card_id)
            .flex_1()
            .min_w_0()
            .px_3p5()
            .py_3()
            .rounded(px(tokens.card_radius))
            .bg(surface)
            .hover(move |style| style.bg(surface_hover))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_2()
            .on_click(cx.listener(move |this, _, window, cx| {
                let ctrl = this.controller.clone();
                this.close_without_blur(window);
                match &action {
                    TrayGridAction::Search(mode) => {
                        ctrl.open_or_toggle_search(false, Some(*mode), cx);
                    }
                    TrayGridAction::Command(cmd) => {
                        if let Err(err) = ctrl.execute_command(cmd, None, cx) {
                            tracing::warn!(
                                cmd_id = %cmd,
                                error = %err,
                                "tray entry command failed"
                            );
                        }
                    }
                }
            }))
            .child(div().flex_shrink_0().child(plugin_icon(
                tile.icon_key.as_deref(),
                18.0,
                primary,
            )))
            .child(
                Label::new(tile.label)
                    .id(label_id)
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg),
            )
            .into_any_element()
    }
}

impl Render for TrayPopoverView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let primary = theme.primary;

        let stats = self.controller.services().index_engine.stats();
        let formatted_count = format_thousands(stats.file_count);
        let (dot_color, status_text) = if stats.is_paused {
            (muted, format!("索引已暂停 · 共 {formatted_count} 个文件"))
        } else if stats.is_scanning {
            (
                primary,
                format!("索引扫描中… · 当前 {formatted_count} 个文件"),
            )
        } else {
            (
                rgb(0x57ab5a).into(),
                format!("索引已更新 · 共 {formatted_count} 个文件"),
            )
        };

        let (auto_launch, index_paused) = {
            let s = self.controller.services().settings.read();
            (s.auto_launch, s.index_paused)
        };
        let autolaunch_available = self.controller.services().autolaunch.is_some();
        self.official_entries = read_official_tray_entries(&self.controller);
        let tiles = self.build_grid_tiles();

        let mut grid_rows = Vec::new();
        let mut iter = tiles.into_iter();
        let mut row_idx = 0usize;
        while let Some(first) = iter.next() {
            let second = iter.next();
            let first_el = self.render_grid_tile(first, cx);
            let row = div()
                .id(("tray-grid-row", row_idx))
                .w_full()
                .flex()
                .items_center()
                .gap_2p5()
                .child(first_el)
                .when_some(second, |el, right| {
                    el.child(self.render_grid_tile(right, cx))
                });
            grid_rows.push(row);
            row_idx += 1;
        }

        let status_dot = {
            let dot = div()
                .id("tray-index-status-dot")
                .flex_shrink_0()
                .w(px(8.0))
                .h(px(8.0))
                .rounded_full()
                .bg(dot_color);
            if stats.is_scanning {
                dot.with_animation(
                    "tray-status-scan-pulse",
                    Animation::new(MOTION_PULSE)
                        .repeat()
                        .with_easing(pulsating_between(0.35, 1.0)),
                    |el, delta| el.opacity(delta),
                )
                .into_any_element()
            } else {
                dot.into_any_element()
            }
        };

        div()
            .id("tray-popover-root")
            .role(Role::Dialog)
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .border_1()
            .border_color(border)
            .when(self.rounded_corners, |el| {
                el.rounded(px(design_tokens(cx).window_radius))
                    .overflow_hidden()
            })
            .p_4()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, _| {
                if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.close_without_blur(window);
                }
            }))
            .child(
                div()
                    .id("tray-popover-content")
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    // Header: mascot + title + live dot status
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                img(nianova_mascot_source())
                                    .id("tray-brand-mascot")
                                    .with_fallback(|| {
                                        div().w(px(56.0)).h(px(45.0)).into_any_element()
                                    })
                                    .flex_shrink_0()
                                    .w(px(56.0))
                                    .h(px(45.0))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        Label::new("Nianova")
                                            .id("tray-brand-title")
                                            .truncate()
                                            .text_base()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(fg),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(status_dot)
                                            .child(
                                                Label::new(status_text)
                                                    .id("tray-index-status")
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(muted),
                                            ),
                                    ),
                            ),
                    )
                    // 2-column quick action grid
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .children(grid_rows),
                    )
                    .when_some(self.status_error.clone(), |el, msg| {
                        el.child(
                            div()
                                .w_full()
                                .child(
                                    Label::new(msg)
                                        .id("tray-status-error")
                                        .text_xs()
                                        .text_color(danger)
                                        .whitespace_normal(),
                                )
                                .with_animation(
                                    "tray-status-error-enter",
                                    Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                                    |el, delta| el.opacity(delta),
                                ),
                        )
                    })
                    // Switch rows with top dividers and subtitles (matching 软件说明 图 9)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .w_full()
                                    .py_3()
                                    .border_t_1()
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
                                                Label::new("开机自启")
                                                    .id("tray-autolaunch-label")
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(fg),
                                            )
                                            .child(
                                                Label::new("登录系统后自动在托盘待命")
                                                    .id("tray-autolaunch-desc")
                                                    .text_xs()
                                                    .text_color(muted),
                                            ),
                                    )
                                    .child(
                                        Switch::new("tray-autolaunch-switch")
                                            .large()
                                            .accessibility_label("开机自启")
                                            .checked(auto_launch)
                                            .disabled(!autolaunch_available)
                                            .on_change(cx.listener(
                                                |this, checked: &bool, _, cx| {
                                                    match this
                                                        .controller
                                                        .set_auto_launch(*checked, cx)
                                                    {
                                                        Ok(()) => this.status_error = None,
                                                        Err(err) => {
                                                            this.status_error =
                                                                Some(err.to_string());
                                                        }
                                                    }
                                                    cx.notify();
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .py_3()
                                    .border_t_1()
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
                                                Label::new("暂停索引")
                                                    .id("tray-pause-label")
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(fg),
                                            )
                                            .child(
                                                Label::new("暂停期间不再更新文件索引")
                                                    .id("tray-pause-desc")
                                                    .text_xs()
                                                    .text_color(muted),
                                            ),
                                    )
                                    .child(
                                        Switch::new("tray-pause-switch")
                                            .large()
                                            .accessibility_label("暂停索引")
                                            .checked(index_paused)
                                            .on_change(cx.listener(
                                                |this, checked: &bool, _, cx| {
                                                    match this
                                                        .controller
                                                        .set_index_paused(*checked, cx)
                                                    {
                                                        Ok(()) => this.status_error = None,
                                                        Err(err) => {
                                                            this.status_error =
                                                                Some(err.to_string());
                                                        }
                                                    }
                                                    cx.notify();
                                                },
                                            )),
                                    ),
                            ),
                    )
                    // Equal-width footer buttons: Settings (primary) + Quit (danger)
                    .child(
                        div()
                            .w_full()
                            .mt_auto()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child({
                                let has_update = crate::settings_about::has_pending_update_badge(
                                    self.controller.services().updater.as_ref(),
                                );
                                let target_tab = if has_update {
                                    SettingsTab::About
                                } else {
                                    SettingsTab::General
                                };
                                let btn = primary_button("tray-settings-btn", "设置", cx)
                                    .large()
                                    .h(px(38.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .w_full()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let ctrl = this.controller.clone();
                                        this.close_without_blur(window);
                                        ctrl.open_settings(target_tab, cx);
                                    }));
                                div().relative().flex_1().child(btn).when(
                                    has_update,
                                    |el| {
                                        el.child(
                                            div()
                                                .w(px(8.0))
                                                .h(px(8.0))
                                                .rounded_full()
                                                .bg(danger)
                                                .absolute()
                                                .right_2()
                                                .top_2(),
                                        )
                                    },
                                )
                            })
                            .child(
                                danger_button("tray-quit-btn", "退出 Nianova", cx)
                                    .large()
                                    .h(px(38.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .flex_1()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.closing_by_action = true;
                                        this.controller.quit(cx);
                                    })),
                            ),
                    )
                    .with_animation(
                        "tray-popover-enter",
                        Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()),
                        |el, delta| {
                            el.opacity(0.88 + 0.12 * delta)
                                .mt(px((1.0 - delta) * 6.0))
                        },
                    ),
            )
    }
}
