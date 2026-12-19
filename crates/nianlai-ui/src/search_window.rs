//! Single-instance Quick/Full search window with 280ms bounds animation.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, VirtualListScrollHandle,
    input::{Input, InputEvent, InputState},
    label::Label,
    menu::{ContextMenuExt as _, PopupMenuItem},
    status_bar::StatusBar,
    v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianlai_core::{
    CMD_FILE_DELETE, CMD_FILE_OPEN, CMD_FILE_RENAME, CMD_FILE_REVEAL, CMD_SEARCH_TOGGLE,
    EXT_PREVIEW_ID,
};
use nianlai_ext_sdk::{FileCategory, FileEntry, PreviewContent, SearchQuery, SearchResultItem};
use nianlai_index::{CategoryCounts, IndexStats};
use nianlai_platform::{PhysRect, PlatformWindow, PlatformWindowShim as _, compute_search_rects};

use crate::design::{
    m3_chip, m3_empty_state, m3_filled_pill_button, m3_kbd, m3_separator, m3_status_badge,
    m3_surface_card, m3_text_button, m3_tonal_button,
};
use crate::format::{format_bytes, format_timestamp, truncate_middle_path};
use crate::runtime::{AppServices, SearchMode, UiController};

pub const ANIM_DURATION: Duration = Duration::from_millis(280);
/// Ignore transient deactivation bounces immediately after showing a popup window.
const BLUR_GRACE_PERIOD: Duration = Duration::from_millis(250);
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(30);
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(60);
const QUICK_RESULT_LIMIT: usize = 50;
const FULL_RESULT_LIMIT: usize = 200;
const MAX_PREVIEW_TEXT_BYTES: usize = 16 * 1024;
const RESULT_ROW_HEIGHT: f32 = 58.0;

pub(crate) fn compute_result_row_height(font_size_px: f32) -> f32 {
    (RESULT_ROW_HEIGHT * (font_size_px / 14.0).max(1.0)).round()
}

struct AnimState {
    anim_gen: u64,
    target_mode: SearchMode,
    from: PhysRect,
    to: PhysRect,
    start: Instant,
    last_frame: Instant,
    frames: u32,
    max_gap_ms: f64,
}

struct AnimStep {
    anim_gen: u64,
    hwnd: isize,
    rect: PhysRect,
    ensure_topmost: bool,
    target_mode: SearchMode,
    done: bool,
    total_ms: f64,
    frames: u32,
    max_gap_ms: f64,
}

fn read_preview_active(services: &AppServices) -> bool {
    services
        .ext_manager
        .read()
        .list_statuses()
        .into_iter()
        .any(|s| s.manifest.id == EXT_PREVIEW_ID && s.active)
}

fn read_search_hotkey_hint(services: &AppServices) -> String {
    services
        .ext_manager
        .read()
        .hotkeys()
        .list()
        .into_iter()
        .find(|b| b.id == CMD_SEARCH_TOGGLE)
        .map(|b| b.current.display())
        .unwrap_or_else(|| "Alt+Space".to_owned())
}

/// Dual-mode search view sharing one `Entity<SearchView>` across Quick and Full modes.
pub struct SearchView {
    controller: UiController,
    hwnd: Option<isize>,
    mode: SearchMode,
    input_state: Entity<InputState>,
    rename_input_state: Entity<InputState>,
    rename_target: Option<FileEntry>,
    query_text: String,
    selected_category: FileCategory,
    results: Vec<SearchResultItem>,
    result_row_height: f32,
    result_item_sizes: Rc<Vec<Size<Pixels>>>,
    category_counts: CategoryCounts,
    index_stats: IndexStats,
    selected_idx: usize,
    hovered_idx: Option<usize>,
    result_scroll: VirtualListScrollHandle,
    show_sidebar: bool,
    show_preview: bool,
    preview_active: bool,
    hotkey_hint: String,
    preview_content: Option<PreviewContent>,
    preview_error: Option<String>,
    active_query_gen: u64,
    latest_query_gen: Arc<AtomicU64>,
    preview_gen: u64,
    status_message: Option<String>,
    anim: Option<AnimState>,
    anim_gen: u64,
    allow_blur_hide: bool,
    visible: bool,
    shown_at: Instant,
    scan_poll_scheduled: bool,
    _subscriptions: Vec<Subscription>,
}

impl SearchView {
    pub fn new(
        controller: UiController,
        window: &mut Window,
        cx: &mut Context<Self>,
        allow_blur_hide: bool,
    ) -> Self {
        let hwnd = PlatformWindow::extract_hwnd(window);
        let input_state = cx.new(|cx| {
            InputState::new(window, cx).placeholder("搜索文件、应用或输入拼音…")
        });
        let rename_input_state =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入新文件名"));

        let shown_at = Instant::now();
        // Focus immediately AND reaffirm on the next frame once Win32 finishes WM_ACTIVATE.
        input_state.update(cx, |state, cx| state.focus(window, cx));
        let input_for_frame = input_state.clone();
        window.on_next_frame(move |window, cx| {
            input_for_frame.update(cx, |state, cx| state.focus(window, cx));
        });

        if let Some(h) = hwnd {
            let (topmost, toolwindow) = PlatformWindow::read_ex_style_flags(h);
            let dpi = PlatformWindow::dpi_for_window(h);
            let actual = PlatformWindow::get_window_rect_phys(h);
            let win_handle = window.window_handle();
            let weak = cx.entity().downgrade();
            tracing::debug!(
                hwnd = format_args!("0x{h:x}"),
                topmost,
                toolwindow,
                dpi,
                ?actual,
                "SearchWindow created"
            );
            // Defer Win32 ShowWindow/SetForegroundWindow/SetFocus outside GPUI's App borrow.
            cx.spawn(async move |_, cx| {
                let fg_ok = PlatformWindow::force_foreground(h);
                tracing::debug!(
                    hwnd = format_args!("0x{h:x}"),
                    fg_ok,
                    "SearchWindow deferred force_foreground"
                );
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        if this.visible && this.rename_target.is_none() {
                            this.input_state
                                .update(cx, |state, cx| state.focus(window, cx));
                        }
                    });
                });
            })
            .detach();
        } else {
            tracing::error!("failed to extract native window handle from GPUI Window");
        }

        let input_sub = cx.subscribe_in(&input_state, window, |this, entity, ev, _, cx| {
            match ev {
                InputEvent::Change => {
                    this.query_text = entity.read(cx).value().to_string();
                    this.status_message = None;
                    this.selected_idx = 0;
                    this.schedule_search(true, cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } if this.rename_target.is_none() => {
                    this.activate_selected(cx);
                }
                _ => {}
            }
        });

        let rename_sub =
            cx.subscribe_in(&rename_input_state, window, |this, _, ev, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) && this.rename_target.is_some() {
                    this.confirm_rename(window, cx);
                }
            });

        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            if active {
                if this.visible && this.rename_target.is_none() {
                    this.input_state
                        .update(cx, |state, cx| state.focus(window, cx));
                }
            } else if this.visible && this.allow_blur_hide {
                if this.shown_at.elapsed() < BLUR_GRACE_PERIOD {
                    return;
                }
                this.hide("blur", cx);
                cx.notify();
            }
        });

        let services = controller.services();
        let index_stats = services.index_engine.stats();
        let preview_active = read_preview_active(services);
        let hotkey_hint = read_search_hotkey_hint(services);
        let result_row_height = compute_result_row_height(f32::from(cx.theme().font_size));

        let mut view = Self {
            controller,
            hwnd,
            mode: SearchMode::Quick,
            input_state,
            rename_input_state,
            rename_target: None,
            query_text: String::new(),
            selected_category: FileCategory::All,
            results: Vec::new(),
            result_row_height,
            result_item_sizes: Rc::new(Vec::new()),
            category_counts: CategoryCounts::default(),
            index_stats,
            selected_idx: 0,
            hovered_idx: None,
            result_scroll: VirtualListScrollHandle::new(),
            show_sidebar: true,
            show_preview: true,
            preview_active,
            hotkey_hint,
            preview_content: None,
            preview_error: None,
            active_query_gen: 0,
            latest_query_gen: Arc::new(AtomicU64::new(0)),
            preview_gen: 0,
            status_message: None,
            anim: None,
            anim_gen: 0,
            allow_blur_hide,
            visible: true,
            shown_at,
            scan_poll_scheduled: false,
            _subscriptions: vec![input_sub, rename_sub, activation_sub],
        };
        view.schedule_search(false, cx);
        view
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let t0 = Instant::now();
        self.visible = true;
        self.shown_at = t0;
        self.status_message = None;
        self.preview_active = read_preview_active(self.controller.services());
        self.hotkey_hint = read_search_hotkey_hint(self.controller.services());
        self.input_state
            .update(cx, |state, cx| state.focus(window, cx));
        let input_for_frame = self.input_state.clone();
        window.on_next_frame(move |window, cx| {
            input_for_frame.update(cx, |state, cx| state.focus(window, cx));
        });
        if let Some(h) = self.hwnd {
            let win_handle = window.window_handle();
            let weak = cx.entity().downgrade();
            // Defer Win32 ShowWindow/SetForegroundWindow/SetFocus outside GPUI's App borrow.
            cx.spawn(async move |_, cx| {
                let should_show = weak.read_with(cx, |this, _| this.visible).unwrap_or(false);
                if !should_show {
                    return;
                }
                let fg_ok = PlatformWindow::force_foreground(h);
                tracing::debug!(
                    hwnd = format_args!("0x{h:x}"),
                    fg_ok,
                    "SearchWindow warm show deferred force_foreground"
                );
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        if this.visible && this.rename_target.is_none() {
                            this.input_state
                                .update(cx, |state, cx| state.focus(window, cx));
                        }
                    });
                });
            })
            .detach();
        }
        tracing::debug!(
            wake_ms = format_args!("{:.2}", t0.elapsed().as_secs_f64() * 1000.0),
            mode = ?self.mode,
            "SearchWindow warm show"
        );
        self.schedule_search(false, cx);
        cx.notify();
    }

    pub fn hide(&mut self, reason: &str, cx: &mut Context<Self>) {
        self.visible = false;
        self.anim = None;
        self.anim_gen = self.anim_gen.wrapping_add(1);
        self.rename_target = None;
        if let Some(h) = self.hwnd {
            let weak = cx.entity().downgrade();
            cx.spawn(async move |_, cx| {
                let should_hide = weak.read_with(cx, |this, _| !this.visible).unwrap_or(false);
                if should_hide {
                    PlatformWindow::hide_window(h);
                }
            })
            .detach();
        }
        tracing::debug!(reason, "SearchWindow hidden (kept warm)");
    }

    pub fn refresh_search(&mut self, cx: &mut Context<Self>) {
        self.preview_active = read_preview_active(self.controller.services());
        if !self.preview_active {
            self.preview_content = None;
            self.preview_error = None;
        }
        self.schedule_search(false, cx);
        cx.notify();
    }

    pub fn refresh_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.hotkey_hint = read_search_hotkey_hint(self.controller.services());
        cx.notify();
    }

    /// Recomputes layout metrics that scale with the active theme font size.
    pub fn refresh_appearance(&mut self, cx: &mut Context<Self>) {
        self.result_row_height = compute_result_row_height(f32::from(cx.theme().font_size));
        self.result_item_sizes = Rc::new(vec![
            size(px(0.0), px(self.result_row_height));
            self.results.len()
        ]);
        cx.notify();
    }

    /// Updates cached index stats and re-runs the active search/empty view while visible.
    pub fn refresh_index_status(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.index_stats = self.controller.services().index_engine.stats();
        if self.visible {
            if self.index_stats.is_scanning {
                self.ensure_scan_poll(cx);
            }
            self.schedule_search(false, cx);
        }
        cx.notify();
    }

    pub fn toggle_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.mode {
            SearchMode::Quick => SearchMode::Full,
            SearchMode::Full => SearchMode::Quick,
        };
        self.animate_to_mode(next, window, cx);
    }

    pub fn animate_to_mode(
        &mut self,
        target: SearchMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(h) = self.hwnd else {
            self.mode = target;
            self.schedule_search(false, cx);
            cx.notify();
            return;
        };
        let (work, dpi) = PlatformWindow::monitor_work_area_and_dpi_for_hwnd(h);
        let (quick, full) = compute_search_rects(work, dpi);
        let from = PlatformWindow::get_window_rect_phys(h).unwrap_or(match self.mode {
            SearchMode::Quick => quick,
            SearchMode::Full => full,
        });
        let to = match target {
            SearchMode::Quick => quick,
            SearchMode::Full => full,
        };
        let now = Instant::now();
        self.mode = target;
        self.anim_gen = self.anim_gen.wrapping_add(1);
        let anim_gen = self.anim_gen;
        self.anim = Some(AnimState {
            anim_gen,
            target_mode: target,
            from,
            to,
            start: now,
            last_frame: now,
            frames: 0,
            max_gap_ms: 0.0,
        });
        tracing::info!(?target, dpi, ?from, ?to, "SearchWindow bounds animation start");
        self.schedule_anim_step(window, cx);
        self.schedule_search(false, cx);
        cx.notify();
    }

    fn schedule_anim_step(&self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            let win_handle = window.window_handle();
            let step = weak
                .update(cx, |this, _| this.compute_next_anim_step())
                .ok()
                .flatten();
            let Some(step) = step else {
                return;
            };
            // Dispatch SetWindowPos outside GPUI's App/Window RefCell borrow to avoid
            // synchronous WM_MOVE/WM_SIZE/WM_ACTIVATE re-entrancy.
            cx.spawn(async move |cx| {
                let still_valid = weak
                    .read_with(cx, |this, _| this.anim_gen == step.anim_gen && this.visible)
                    .unwrap_or(false);
                if !still_valid {
                    return;
                }
                PlatformWindow::set_window_bounds_phys(step.hwnd, step.rect, step.ensure_topmost);
                if step.done {
                    let actual = PlatformWindow::get_window_rect_phys(step.hwnd);
                    tracing::info!(
                        target = ?step.target_mode,
                        total_ms = format_args!("{:.1}", step.total_ms),
                        frames = step.frames,
                        max_gap_ms = format_args!("{:.1}", step.max_gap_ms),
                        final_rect = ?actual,
                        "SearchWindow bounds animation done"
                    );
                }
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        if this.anim_gen != step.anim_gen || !this.visible {
                            return;
                        }
                        if step.done {
                            if this.rename_target.is_none() {
                                this.input_state
                                    .update(cx, |state, cx| state.focus(window, cx));
                            }
                            if this.mode == SearchMode::Full
                                && this.show_preview
                                && this.preview_active
                            {
                                this.schedule_preview(false, cx);
                            }
                        } else {
                            this.schedule_anim_step(window, cx);
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
        });
    }

    fn compute_next_anim_step(&mut self) -> Option<AnimStep> {
        let mut anim = self.anim.take()?;
        let hwnd = self.hwnd?;
        if anim.anim_gen != self.anim_gen || !self.visible {
            return None;
        }
        let now = Instant::now();
        let gap_ms = now.duration_since(anim.last_frame).as_secs_f64() * 1000.0;
        anim.last_frame = now;
        anim.frames += 1;
        if anim.frames > 1 && gap_ms > anim.max_gap_ms {
            anim.max_gap_ms = gap_ms;
        }
        let elapsed = now.duration_since(anim.start);
        let t = (elapsed.as_secs_f64() / ANIM_DURATION.as_secs_f64()).clamp(0.0, 1.0) as f32;
        let eased = 1.0 - (1.0 - t).powi(3);
        let rect = anim.from.lerp(anim.to, eased);
        let done = t >= 1.0;
        let step = AnimStep {
            anim_gen: anim.anim_gen,
            hwnd,
            rect,
            ensure_topmost: anim.frames == 1,
            target_mode: anim.target_mode,
            done,
            total_ms: elapsed.as_secs_f64() * 1000.0,
            frames: anim.frames,
            max_gap_ms: anim.max_gap_ms,
        };
        if !done {
            self.anim = Some(anim);
        }
        Some(step)
    }

    fn schedule_search(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let services = self.controller.services().clone();
        let my_gen = services.index_engine.next_query_gen();
        self.active_query_gen = my_gen;
        self.latest_query_gen.store(my_gen, Ordering::Relaxed);

        let query = self.query_text.clone();
        let category = self.selected_category;
        let limit = if self.mode == SearchMode::Full {
            FULL_RESULT_LIMIT
        } else {
            QUICK_RESULT_LIMIT
        };
        let providers = services.ext_manager.read().search_providers();
        self.preview_active = read_preview_active(&services);

        let weak = cx.entity().downgrade();
        let index_engine = services.index_engine.clone();
        let storage = services.storage.clone();
        let latest_query_gen = Arc::clone(&self.latest_query_gen);

        cx.spawn(async move |_, cx| {
            if debounce {
                cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            }
            if latest_query_gen.load(Ordering::Relaxed) != my_gen {
                return;
            }
            let bg_task = cx.background_executor().spawn(async move {
                if latest_query_gen.load(Ordering::Relaxed) != my_gen {
                    return None;
                }
                let mru_rows = storage.db().list_mru(100).unwrap_or_default();
                let mut mru_boost = HashMap::with_capacity(mru_rows.len());
                for (rank, row) in mru_rows.into_iter().enumerate() {
                    let freq_bonus = (row.open_count.min(50) as i64) * 80;
                    let recency_bonus = (100i64.saturating_sub(rank as i64)) * 5;
                    mru_boost.insert(row.path, freq_bonus + recency_bonus);
                }

                let (mut index_items, counts) =
                    index_engine.search(&query, category, limit, &mru_boost, my_gen)?;

                let trimmed = query.trim();
                let mut merged = Vec::new();
                if !trimmed.is_empty() && !providers.is_empty() {
                    let sq = SearchQuery {
                        text: trimmed.to_owned(),
                        category,
                        limit: 10,
                    };
                    let mut top_rows = Vec::new();
                    let mut other_provider_rows = Vec::new();
                    for provider in providers {
                        for item in provider.query(&sq) {
                            if item.is_top_row {
                                top_rows.push(item);
                            } else {
                                other_provider_rows.push(item);
                            }
                        }
                    }
                    merged.extend(top_rows);
                    merged.extend(other_provider_rows);
                }
                merged.append(&mut index_items);
                merged.truncate(limit);
                let stats = index_engine.stats();
                Some((merged, counts, stats))
            });

            let Some((items, counts, stats)) = bg_task.await else {
                return;
            };

            let _ = weak.update(cx, |this, cx| {
                if this.active_query_gen != my_gen {
                    return;
                }
                this.result_item_sizes = Rc::new(vec![
                    size(px(0.0), px(this.result_row_height));
                    items.len()
                ]);
                this.results = items;
                this.category_counts = counts;
                this.index_stats = stats;
                if this.selected_idx >= this.results.len() {
                    this.selected_idx = this.results.len().saturating_sub(1);
                }
                if this.mode == SearchMode::Full && this.show_preview {
                    this.schedule_preview(false, cx);
                }
                if this.visible && this.index_stats.is_scanning {
                    this.ensure_scan_poll(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_scan_poll(&mut self, cx: &mut Context<Self>) {
        if self.scan_poll_scheduled {
            return;
        }
        self.scan_poll_scheduled = true;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.scan_poll_scheduled = false;
                if !this.visible {
                    return;
                }
                let prev_scanning = this.index_stats.is_scanning;
                let prev_count = this.index_stats.file_count;
                this.index_stats = this.controller.services().index_engine.stats();
                if this.index_stats.is_scanning {
                    this.ensure_scan_poll(cx);
                } else if prev_scanning || this.index_stats.file_count != prev_count {
                    this.schedule_search(false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn schedule_preview(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let my_gen = self.preview_gen;

        let ext_manager = self.controller.services().ext_manager.clone();
        self.preview_active = read_preview_active(self.controller.services());

        let Some(entry) = self
            .results
            .get(self.selected_idx)
            .and_then(|item| item.file_entry.clone())
        else {
            self.preview_content = None;
            self.preview_error = None;
            return;
        };

        if !self.preview_active || self.mode != SearchMode::Full || !self.show_preview {
            self.preview_content = None;
            self.preview_error = None;
            return;
        }

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            if debounce {
                cx.background_executor().timer(PREVIEW_DEBOUNCE).await;
            }
            let bg = cx
                .background_executor()
                .spawn(async move { ext_manager.read().preview_for(&entry) });
            let result = bg.await;
            let _ = weak.update(cx, |this, cx| {
                if this.preview_gen != my_gen {
                    return;
                }
                match result {
                    Ok(content) => {
                        this.preview_content = content;
                        this.preview_error = None;
                    }
                    Err(err) => {
                        this.preview_content = None;
                        this.preview_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_index(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.results.is_empty() {
            return;
        }
        let clamped = idx.min(self.results.len() - 1);
        if clamped != self.selected_idx {
            self.selected_idx = clamped;
            self.result_scroll.scroll_to_item(clamped, ScrollStrategy::Top);
            if self.mode == SearchMode::Full && self.show_preview {
                self.schedule_preview(true, cx);
            }
            cx.notify();
        }
    }

    fn activate_selected(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.results.get(self.selected_idx).cloned() else {
            return;
        };
        if let Some(cmd_id) = item.command_id {
            match self
                .controller
                .execute_command(&cmd_id, item.payload.as_deref(), cx)
            {
                Ok(()) => self.status_message = Some(format!("已执行：{}", item.title)),
                Err(err) => self.status_message = Some(err.to_string()),
            }
            cx.notify();
            return;
        }
        if let Some(entry) = item.file_entry
            && let Err(err) = self
                .controller
                .execute_file_action(CMD_FILE_OPEN, &entry, cx)
        {
            self.status_message = Some(err.to_string());
            cx.notify();
        }
    }

    fn run_context_action(
        &mut self,
        action_id: &str,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action_id == CMD_FILE_RENAME {
            let current_name = entry.name.clone();
            self.rename_target = Some(entry.clone());
            self.rename_input_state.update(cx, |state, cx| {
                state.set_value(current_name, window, cx);
                state.focus(window, cx);
            });
            cx.notify();
            return;
        }
        match self.controller.execute_file_action(action_id, entry, cx) {
            Ok(()) => {
                if action_id == nianlai_core::CMD_FILE_COPY_PATH {
                    self.status_message = Some("路径已复制到剪贴板".to_owned());
                } else if action_id == CMD_FILE_DELETE {
                    self.status_message = Some(format!("正在移至回收站：{}", entry.name));
                }
            }
            Err(err) => {
                self.status_message = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn confirm_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.rename_target.take() else {
            return;
        };
        let new_name = self.rename_input_state.read(cx).value().to_string();
        match self.controller.rename_file(&entry, new_name.trim(), cx) {
            Ok(_) => {
                self.status_message = Some(format!("已重命名为：{}", new_name.trim()));
            }
            Err(err) => {
                self.status_message = Some(err.to_string());
            }
        }
        self.input_state
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rename_target = None;
        self.input_state
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }
}

impl Render for SearchView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let surface = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.primary;
        let is_full = self.mode == SearchMode::Full;
        let is_empty_query = self.query_text.trim().is_empty();
        let preview_visible = is_full && self.show_preview && self.preview_active;
        let hotkey_hint = self.hotkey_hint.clone();

        let path_max_chars = if is_full {
            match (self.show_sidebar, preview_visible) {
                (true, true) => 48,
                (true, false) | (false, true) => 68,
                (false, false) => 88,
            }
        } else {
            54
        };

        let selected_entry = self
            .results
            .get(self.selected_idx)
            .and_then(|item| item.file_entry.clone());

        let status_summary = if self.index_stats.is_paused {
            format!(
                "{} · 共 {} 个文件",
                self.index_stats.mode.label(),
                self.index_stats.file_count
            )
        } else if self.index_stats.is_scanning {
            format!(
                "{} · 扫描中… ({} 个文件)",
                self.index_stats.mode.label(),
                self.index_stats.file_count
            )
        } else {
            format!(
                "{} · 索引已更新 · 共 {} 个文件",
                self.index_stats.mode.label(),
                self.index_stats.file_count
            )
        };

        let status_left = if let Some(ref msg) = self.status_message {
            msg.clone()
        } else if is_full {
            status_summary
        } else {
            format!("↑↓ 选择 · Enter 打开 · 右键 菜单 · {hotkey_hint} 展开 · Esc 隐藏")
        };

        let view_entity = cx.entity().clone();
        let item_sizes = self.result_item_sizes.clone();
        let is_results_empty = self.results.is_empty();

        div()
            .id("search-root")
            .role(Role::Group)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        if this.rename_target.is_some() {
                            this.cancel_rename(window, cx);
                        } else if this.mode == SearchMode::Full {
                            this.animate_to_mode(SearchMode::Quick, window, cx);
                        } else {
                            this.hide("escape", cx);
                            cx.notify();
                        }
                    }
                    "up" if this.rename_target.is_none() => {
                        if this.selected_idx > 0 {
                            this.select_index(this.selected_idx - 1, cx);
                        }
                    }
                    "down"
                        if this.rename_target.is_none()
                            && this.selected_idx + 1 < this.results.len() =>
                    {
                        this.select_index(this.selected_idx + 1, cx);
                    }
                    _ => {}
                }
            }))
            // Pill search header
            .child(
                div()
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(40.0))
                            .px_3p5()
                            .rounded_full()
                            .bg(surface)
                            .border_1()
                            .border_color(border)
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new("⌕")
                                    .id("search-icon-glyph")
                                    .text_base()
                                    .text_color(muted),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.input_state)
                                        .appearance(false)
                                        .bordered(false)
                                        .cleanable(true),
                                ),
                            )
                            .child(m3_kbd(hotkey_hint)),
                    )
                    .when(is_full, |el| {
                        el.child(
                            m3_text_button(
                                "toggle-sidebar-btn",
                                if self.show_sidebar {
                                    "隐藏分类"
                                } else {
                                    "显示分类"
                                },
                            )
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_sidebar = !this.show_sidebar;
                                cx.notify();
                            })),
                        )
                        .when(self.preview_active, |el| {
                            el.child(
                                m3_text_button(
                                    "toggle-preview-btn",
                                    if self.show_preview {
                                        "隐藏预览"
                                    } else {
                                        "显示预览"
                                    },
                                )
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_preview = !this.show_preview;
                                    if this.show_preview {
                                        this.schedule_preview(false, cx);
                                    }
                                    cx.notify();
                                })),
                            )
                        })
                    })
                    .child(
                        m3_filled_pill_button(
                            "toggle-mode-btn",
                            if is_full { "收起" } else { "完整搜索" },
                        )
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_mode(window, cx);
                        })),
                    ),
            )
            // Inline rename bar
            .when_some(self.rename_target.clone(), |el, target| {
                el.child(
                    div()
                        .px_4()
                        .py_2()
                        .bg(surface)
                        .border_b_1()
                        .border_color(border)
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Label::new(format!(
                                "重命名 {}",
                                truncate_middle_path(&target.name, 24)
                            ))
                            .id("rename-target-label")
                            .text_xs()
                            .text_color(muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.rename_input_state)),
                        )
                        .child(
                            m3_filled_pill_button("rename-confirm-btn", "确认重命名")
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_rename(window, cx);
                                })),
                        )
                        .child(
                            m3_text_button("rename-cancel-btn", "取消")
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_rename(window, cx);
                                })),
                        ),
                )
            })
            // Body
            .child(
                div()
                    .flex_1()
                    .flex()
                    .min_h_0()
                    .bg(bg)
                    // Left category sidebar (Full mode)
                    .when(is_full && self.show_sidebar, |el| {
                        el.child(
                            div()
                                .id("category-sidebar")
                                .w(px(168.0))
                                .border_r_1()
                                .border_color(border)
                                .p_2p5()
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div().px_2().pb_1().child(
                                        Label::new("分类筛选")
                                            .id("category-sidebar-heading")
                                            .text_xs()
                                            .text_color(muted),
                                    ),
                                )
                                .children(FileCategory::all_filters().iter().copied().map(
                                    |cat| {
                                        let active = self.selected_category == cat;
                                        let count = self.category_counts.get(cat);
                                        let row_bg = if active {
                                            accent.opacity(0.14)
                                        } else {
                                            bg
                                        };
                                        let label_color = if active { accent } else { fg };
                                        let cat_idx = cat as usize;
                                        div()
                                            .id(("cat-filter", cat_idx))
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded_full()
                                            .bg(row_bg)
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.selected_category = cat;
                                                this.selected_idx = 0;
                                                this.schedule_search(false, cx);
                                                cx.notify();
                                            }))
                                            .child(
                                                Label::new(cat.label())
                                                    .id(("cat-filter-label", cat_idx))
                                                    .text_sm()
                                                    .text_color(label_color),
                                            )
                                            .child(
                                                Label::new(count.to_string())
                                                    .id(("cat-filter-count", cat_idx))
                                                    .text_xs()
                                                    .text_color(muted),
                                            )
                                    },
                                )),
                        )
                    })
                    // Center results column
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .pt_1p5()
                                    .when(is_results_empty && is_empty_query, |el| {
                                        el.child(m3_empty_state(
                                            "开始搜索",
                                            "输入关键词或拼音开始搜索文件与应用",
                                        ))
                                    })
                                    .when(is_results_empty && !is_empty_query, |el| {
                                        el.child(m3_empty_state(
                                            "未找到匹配项",
                                            "试试更短的关键词、拼音全拼或首字母",
                                        ))
                                    })
                                    .when(!is_results_empty, |el| {
                                        el.child(
                                            v_virtual_list(
                                                view_entity,
                                                "search-results-vlist",
                                                item_sizes,
                                                move |this, range, _window, cx| {
                                                    let mut rows = Vec::with_capacity(range.len());
                                                    for idx in range {
                                                        if let Some(item) =
                                                            this.results.get(idx).cloned()
                                                        {
                                                            rows.push(this.render_result_row(
                                                                idx,
                                                                item,
                                                                path_max_chars,
                                                                cx,
                                                            ));
                                                        }
                                                    }
                                                    rows
                                                },
                                            )
                                            .track_scroll(&self.result_scroll),
                                        )
                                    }),
                            ),
                    )
                    // Right preview panel (Full mode, auto-hidden when preview module is inactive)
                    .when(preview_visible, |el| {
                        el.child(self.render_preview_panel(selected_entry, cx))
                    }),
            )
            // Bottom status bar
            .child(
                StatusBar::new()
                    .left(status_left)
                    .when(is_full, |bar| {
                        bar.right("↑↓ 选择 · Enter 打开 · 右键 菜单 · Esc 收起")
                    }),
            )
    }
}

impl SearchView {
    fn render_result_row(
        &self,
        idx: usize,
        item: SearchResultItem,
        path_max_chars: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let bg = theme.background;
        let surface = theme.secondary;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.primary;

        let selected = idx == self.selected_idx;
        let hovered = self.hovered_idx == Some(idx);
        let row_bg = if selected {
            accent.opacity(0.14)
        } else if hovered {
            surface
        } else {
            bg
        };
        let badge_text = if item.is_top_row {
            item.source_name.clone()
        } else if let Some(ref e) = item.file_entry {
            e.category.label().to_owned()
        } else {
            item.source_name.clone()
        };
        let badge = if item.is_top_row {
            m3_status_badge(badge_text, cx)
        } else {
            m3_chip(badge_text, selected, cx)
        };
        let subtitle = truncate_middle_path(&item.subtitle, path_max_chars);
        let entry_for_ctx = item.file_entry.clone();

        let base_row = div()
            .id(("result-row", idx))
            .w_full()
            .h(px((self.result_row_height - 4.0).max(54.0)))
            .px_3()
            .py_2()
            .rounded(px(12.0))
            .bg(row_bg)
            .flex()
            .items_center()
            .gap_2p5()
            .cursor_pointer()
            .on_hover(cx.listener(move |this, is_hovered: &bool, _, cx| {
                if *is_hovered {
                    this.hovered_idx = Some(idx);
                } else if this.hovered_idx == Some(idx) {
                    this.hovered_idx = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                this.select_index(idx, cx);
                if ev.click_count() >= 2 {
                    this.activate_selected(cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    this.select_index(idx, cx);
                }),
            )
            .child(badge)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new(item.title)
                            .id(("result-title", idx))
                            .text_sm()
                            .text_color(fg),
                    )
                    .child(
                        Label::new(subtitle)
                            .id(("result-subtitle", idx))
                            .text_xs()
                            .text_color(muted),
                    ),
            )
            .child(
                Label::new(item.kind_label)
                    .id(("result-kind", idx))
                    .text_xs()
                    .text_color(muted),
            );

        let row_element: AnyElement = if let Some(entry) = entry_for_ctx {
            let weak = cx.entity().downgrade();
            let services = self.controller.services().clone();
            base_row
                .context_menu(move |menu, _, _| {
                    let (core_actions, advanced_actions) = services
                        .ext_manager
                        .read()
                        .context_actions_for(&entry);
                    let mut menu = menu.min_w(px(220.0));
                    for act in core_actions {
                        let cmd = act.command_id;
                        let is_delete = cmd == CMD_FILE_DELETE;
                        let entry_c = entry.clone();
                        let weak_c = weak.clone();
                        let mut popup_item = PopupMenuItem::new(act.label).on_click(
                            move |_, window, cx| {
                                let _ = weak_c.update(cx, |this, cx| {
                                    this.run_context_action(&cmd, &entry_c, window, cx);
                                });
                            },
                        );
                        if is_delete {
                            popup_item = popup_item.danger();
                        }
                        menu = menu.item(popup_item);
                    }
                    if !advanced_actions.is_empty() {
                        menu = menu.separator().label("高级操作");
                        for act in advanced_actions {
                            let cmd = act.command_id;
                            let entry_c = entry.clone();
                            let weak_c = weak.clone();
                            let label = act.label;
                            let source_name = act.source_name;
                            let a11y_label = format!("{label}（{source_name}）");
                            menu = menu.item(
                                PopupMenuItem::element(move |_, cx| {
                                    let fg = cx.theme().foreground;
                                    let muted = cx.theme().muted_foreground;
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .child(div().text_sm().text_color(fg).child(label.clone()))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(source_name.clone()),
                                        )
                                })
                                .accessibility_label(a11y_label)
                                .on_click(move |_, window, cx| {
                                    let _ = weak_c.update(cx, |this, cx| {
                                        this.run_context_action(&cmd, &entry_c, window, cx);
                                    });
                                }),
                            );
                        }
                    }
                    menu
                })
                .occlude(true)
                .into_any_element()
        } else {
            base_row.into_any_element()
        };

        div()
            .w_full()
            .h(px(self.result_row_height))
            .px_2()
            .pb_1()
            .child(row_element)
            .into_any_element()
    }

    fn render_preview_panel(
        &self,
        selected_entry: Option<FileEntry>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        div()
            .id("preview-panel")
            .w(px(300.0))
            .border_l_1()
            .border_color(border)
            .p_3p5()
            .flex()
            .flex_col()
            .gap_3()
            .min_h_0()
            .child(
                Label::new("预览与详情")
                    .id("preview-panel-heading")
                    .text_sm()
                    .text_color(fg),
            )
            .child(match selected_entry {
                None => m3_empty_state("未选择结果", "选择一条结果查看详情").into_any_element(),
                Some(entry) => {
                    let open_entry = entry.clone();
                    let reveal_entry = entry.clone();
                    let preview_body = self.render_preview_body(cx);
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            m3_surface_card()
                                .id("preview-content-card")
                                .flex_1()
                                .min_h_0()
                                .content_style(
                                    StyleRefinement::default()
                                        .rounded(px(16.0))
                                        .shadow_none()
                                        .p_2p5()
                                        .gap_0()
                                        .h_full(),
                                )
                                .child(
                                    div()
                                        .id("preview-content-box")
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_y_scroll()
                                        .child(preview_body),
                                ),
                        )
                        .child(m3_separator())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    Label::new(entry.name.clone())
                                        .id("preview-entry-name")
                                        .text_sm()
                                        .text_color(fg),
                                )
                                .child(
                                    Label::new(format!(
                                        "类型：{} · 大小：{}",
                                        entry.category.label(),
                                        if entry.is_dir {
                                            "文件夹".to_owned()
                                        } else {
                                            format_bytes(entry.size_bytes)
                                        }
                                    ))
                                    .id("preview-entry-meta")
                                    .text_xs()
                                    .text_color(muted),
                                )
                                .child(
                                    Label::new(format!(
                                        "修改时间：{}",
                                        format_timestamp(entry.modified_ts)
                                    ))
                                    .id("preview-entry-mtime")
                                    .text_xs()
                                    .text_color(muted),
                                )
                                .child(
                                    Label::new(truncate_middle_path(&entry.path, 42))
                                        .id("preview-entry-path")
                                        .text_xs()
                                        .text_color(muted),
                                ),
                        )
                        .child(
                            div()
                                .pt_1()
                                .bg(bg)
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    m3_filled_pill_button("preview-open-btn", "打开")
                                        .small()
                                        .flex_1()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(err) = this.controller.execute_file_action(
                                                CMD_FILE_OPEN,
                                                &open_entry,
                                                cx,
                                            ) {
                                                this.status_message = Some(err.to_string());
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    m3_tonal_button("preview-reveal-btn", "打开所在位置", cx)
                                        .small()
                                        .flex_1()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(err) = this.controller.execute_file_action(
                                                CMD_FILE_REVEAL,
                                                &reveal_entry,
                                                cx,
                                            ) {
                                                this.status_message = Some(err.to_string());
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .into_any_element()
                }
            })
    }

    fn render_preview_body(&self, cx: &Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;

        if !self.preview_active {
            return Label::new("预览模块未启用，仅显示基础元信息。")
                .text_xs()
                .text_color(muted)
                .into_any_element();
        }
        if let Some(ref err) = self.preview_error {
            return Label::new(format!("预览失败：{err}"))
                .text_xs()
                .text_color(muted)
                .into_any_element();
        }
        match &self.preview_content {
            Some(PreviewContent::Text { text, language }) => {
                let snippet = truncate_utf8_prefix(text, MAX_PREVIEW_TEXT_BYTES);
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when_some(language.clone(), |el, lang| {
                        el.child(Label::new(lang).text_xs().text_color(muted))
                    })
                    .child(Label::new(snippet).text_xs().text_color(fg))
                    .into_any_element()
            }
            Some(PreviewContent::Markdown(md)) => {
                let snippet = truncate_utf8_prefix(md, MAX_PREVIEW_TEXT_BYTES);
                Label::new(snippet)
                    .text_xs()
                    .text_color(fg)
                    .into_any_element()
            }
            Some(PreviewContent::ImagePath(path)) => img(PathBuf::from(path))
                .w_full()
                .h(px(220.0))
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            Some(PreviewContent::MetadataOnly) => Label::new("此文件类型仅展示元信息。")
                .text_xs()
                .text_color(muted)
                .into_any_element(),
            None => Label::new("当前无可用预览提供者，已展示基础元信息。")
                .text_xs()
                .text_color(muted)
                .into_any_element(),
        }
    }
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
