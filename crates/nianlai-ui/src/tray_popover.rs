//! Frameless tray popover view anchored near the system tray icon.

use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, label::Label, switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianlai_core::CMD_SEARCH_TOGGLE;
use nianlai_ext_sdk::TrayEntryContribution;
use nianlai_platform::{PhysRect, PlatformWindow, PlatformWindowShim as _};
use nianlai_ui_sdk::is_hiding_windows_for_desktop_capture;

use crate::assets::nianlai_mascot_source;
use crate::design::{
    design_tokens, ghost_button, kbd, primary_button, separator, status_badge, surface_card,
    tonal_button,
};
use crate::runtime::{SearchMode, SettingsTab, UiController};

pub const POPOVER_WIDTH_DP: f32 = 300.0;
pub const POPOVER_HEIGHT_DP: f32 = 320.0;
const OFFICIAL_ENTRY_ROW_DP: f32 = 40.0;
const MAX_HEIGHT_OFFICIAL_ENTRIES: usize = 4;
const BLUR_GRACE_PERIOD: Duration = Duration::from_millis(150);

/// Computes tray popover height in logical dp for `official_entry_count` active official entries.
pub fn compute_tray_popover_height(official_entry_count: usize) -> f32 {
    POPOVER_HEIGHT_DP
        + (official_entry_count.min(MAX_HEIGHT_OFFICIAL_ENTRIES) as f32 * OFFICIAL_ENTRY_ROW_DP)
}

/// Custom frameless tray popover with core official quick actions and live index stats.
pub struct TrayPopoverView {
    controller: UiController,
    focus_handle: FocusHandle,
    quick_hotkey_hint: Option<String>,
    official_entries: Vec<(TrayEntryContribution, Option<String>)>,
    closing_by_action: bool,
    status_error: Option<String>,
    _activation_sub: Subscription,
}

fn read_quick_hotkey_hint(controller: &UiController) -> Option<String> {
    controller
        .services()
        .ext_manager
        .read()
        .hotkeys()
        .list()
        .into_iter()
        .find(|b| b.id == CMD_SEARCH_TOGGLE)
        .map(|b| b.current.display())
}

fn read_official_tray_entries(
    controller: &UiController,
) -> Vec<(TrayEntryContribution, Option<String>)> {
    let (entries, bindings) = {
        let mgr = controller.services().ext_manager.read();
        (mgr.official_tray_entries(), mgr.hotkeys().list())
    };
    entries
        .into_iter()
        .map(|entry| {
            let live_hint = bindings
                .iter()
                .find(|b| b.command_id == entry.command_id)
                .map(|b| b.current.display())
                .or_else(|| entry.hotkey_hint.clone());
            (entry, live_hint)
        })
        .collect()
}

impl TrayPopoverView {
    pub fn new(
        controller: UiController,
        icon_rect: Option<PhysRect>,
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
            // Defer Win32 ShowWindow/SetForegroundWindow/SetFocus outside GPUI's App borrow.
            cx.spawn(async move |_, cx| {
                let fg_ok = PlatformWindow::force_foreground(hwnd);
                tracing::debug!(
                    hwnd = format_args!("0x{hwnd:x}"),
                    fg_ok,
                    "TrayPopover deferred force_foreground"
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

        let quick_hotkey_hint = read_quick_hotkey_hint(&controller);
        let official_entries = read_official_tray_entries(&controller);

        Self {
            controller,
            focus_handle,
            quick_hotkey_hint,
            official_entries,
            closing_by_action: false,
            status_error: None,
            _activation_sub: activation_sub,
        }
    }

    pub fn refresh_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.quick_hotkey_hint = read_quick_hotkey_hint(&self.controller);
        self.official_entries = read_official_tray_entries(&self.controller);
        cx.notify();
    }

    pub fn refresh_index_status(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    fn close_without_blur(&mut self, window: &mut Window) {
        self.closing_by_action = true;
        self.controller.on_popover_closed(None);
        window.remove_window();
    }
}

impl Render for TrayPopoverView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tokens = design_tokens(cx);
        let bg = theme.background;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let danger = theme.danger;

        let stats = self.controller.services().index_engine.stats();
        let (index_status_label, count_text) = if stats.is_paused {
            ("已暂停", format!("共 {} 个文件", stats.file_count))
        } else if stats.is_scanning {
            ("扫描中…", format!("当前 {} 个文件", stats.file_count))
        } else {
            ("已更新", format!("共 {} 个文件", stats.file_count))
        };

        let (auto_launch, index_paused) = {
            let s = self.controller.services().settings.read();
            (s.auto_launch, s.index_paused)
        };
        let autolaunch_available = self.controller.services().autolaunch.is_some();
        let quick_hotkey_hint = self.quick_hotkey_hint.clone();
        self.official_entries = read_official_tray_entries(&self.controller);
        let official_entries = self.official_entries.clone();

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
            .p_3()
            .gap_2p5()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, _| {
                if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.close_without_blur(window);
                }
            }))
            .child(
                surface_card(cx)
                    .id("tray-header-card")
                    .content_style(
                        StyleRefinement::default()
                            .rounded(px(tokens.card_radius))
                            .shadow_none()
                            .p_2p5()
                            .gap_0(),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                img(nianlai_mascot_source())
                                    .id("tray-brand-mascot")
                                    .with_fallback(|| div().size(px(40.0)).into_any_element())
                                    .w(px(40.0))
                                    .h(px(40.0))
                                    .object_fit(ObjectFit::Contain),
                            )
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
                                            .items_center()
                                            .justify_between()
                                            .gap_1p5()
                                            .child(
                                                Label::new("拈来 Nianlai")
                                                    .id("tray-brand-title")
                                                    .text_sm()
                                                    .text_color(fg),
                                            )
                                            .child(status_badge(index_status_label, cx)),
                                    )
                                    .child(
                                        Label::new(count_text)
                                            .id("tray-index-count")
                                            .text_xs()
                                            .text_color(muted),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                primary_button("tray-quick-search", "快搜", cx)
                                    .flex_1()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let ctrl = this.controller.clone();
                                        this.close_without_blur(window);
                                        ctrl.open_or_toggle_search(
                                            false,
                                            Some(SearchMode::Quick),
                                            cx,
                                        );
                                    })),
                            )
                            .when_some(quick_hotkey_hint, |el, hint| el.child(kbd(hint))),
                    )
                    .child(
                        tonal_button("tray-full-search", "完整搜索", cx)
                            .w_full()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let ctrl = this.controller.clone();
                                this.close_without_blur(window);
                                ctrl.open_or_toggle_search(false, Some(SearchMode::Full), cx);
                            })),
                    )
                    .children(official_entries.into_iter().enumerate().map(
                        |(idx, (entry, hotkey_hint))| {
                            let cmd_id = entry.command_id;
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    tonal_button(("tray-official-entry", idx), entry.label, cx)
                                        .flex_1()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let ctrl = this.controller.clone();
                                            let cmd = cmd_id.clone();
                                            this.close_without_blur(window);
                                            if let Err(err) = ctrl.execute_command(&cmd, None, cx) {
                                                tracing::warn!(
                                                    cmd_id = %cmd,
                                                    error = %err,
                                                    "tray entry command failed"
                                                );
                                            }
                                        })),
                                )
                                .when_some(hotkey_hint, |el, hint| el.child(kbd(hint)))
                        },
                    )),
            )
            .when_some(self.status_error.clone(), |el, msg| {
                el.child(
                    Label::new(msg)
                        .id("tray-status-error")
                        .text_xs()
                        .text_color(danger),
                )
            })
            .child(separator())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new("开机自启")
                                    .id("tray-autolaunch-label")
                                    .text_xs()
                                    .text_color(fg),
                            )
                            .child(
                                Switch::new("tray-autolaunch-switch")
                                    .small()
                                    .checked(auto_launch)
                                    .disabled(!autolaunch_available)
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        match this.controller.set_auto_launch(*checked, cx) {
                                            Ok(()) => this.status_error = None,
                                            Err(err) => {
                                                this.status_error = Some(err.to_string());
                                            }
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new("暂停索引")
                                    .id("tray-pause-label")
                                    .text_xs()
                                    .text_color(fg),
                            )
                            .child(
                                Switch::new("tray-pause-switch")
                                    .small()
                                    .checked(index_paused)
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        match this.controller.set_index_paused(*checked, cx) {
                                            Ok(()) => this.status_error = None,
                                            Err(err) => {
                                                this.status_error = Some(err.to_string());
                                            }
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(separator())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        ghost_button("tray-settings-btn", "设置", cx)
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let ctrl = this.controller.clone();
                                this.close_without_blur(window);
                                ctrl.open_settings(SettingsTab::General, cx);
                            })),
                    )
                    .child(
                        ghost_button("tray-quit-btn", "退出拈来", cx)
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.closing_by_action = true;
                                this.controller.quit(cx);
                            })),
                    ),
            )
    }
}
