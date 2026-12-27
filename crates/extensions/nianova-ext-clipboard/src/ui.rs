//! Optional GPUI popup panel and settings panel owned by `official.clipboard`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, StyledExt as _,
    input::{Copy as CopyInput, Delete, DeleteToNextWordEnd, Input, InputEvent, InputState},
    label::Label,
    scroll::ScrollableElement as _,
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, AnyWindowHandle, App, AppContext as _, Bounds,
    Context, Entity, Global, Image, ImageFormat, InteractiveElement as _, IntoElement,
    KeyDownEvent, ObjectFit, ParentElement as _, Render, Role, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription, Task, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, ease_out_quint, img,
    open_window, point, px, size,
};
use nianova_ext_sdk::{NianovaError, Result};
use nianova_ui_sdk::design::{
    MOTION_FAST, MOTION_NORMAL, chip, danger_button, design_tokens, empty_state, kbd,
    outlined_card, primary_button, progress_bar, secondary_button, separator, setting_row,
    status_badge, surface_card, tonal_button,
};
use nianova_ui_sdk::{
    ExtensionUiContext, SettingsPanelFactory, WindowAnchorRect, WindowCornerPreference,
    WindowSlotContext, WindowSlotFactory, is_hiding_windows_for_desktop_capture,
};
use parking_lot::Mutex;

use crate::ClipboardService;
use crate::model::{
    CMD_CLIPBOARD_TOGGLE, ClipboardFilter, ClipboardRecord, ClipboardRecordKind, ClipboardSettings,
    EXT_CLIPBOARD_ID, MAX_IMAGE_MB_PRESETS, MAX_ITEMS_PRESETS, MAX_STORAGE_MB_PRESETS,
    format_bytes, format_short_time,
};

const POPUP_WIDTH_DP: f32 = 540.0;
const POPUP_HEIGHT_DP: f32 = 620.0;
const POPUP_MARGIN_DP: f32 = 24.0;
const BLUR_GRACE_PERIOD: Duration = Duration::from_millis(250);
const REFRESH_POLL_INTERVAL: Duration = Duration::from_millis(150);

fn should_close_on_blur(
    allowed: bool,
    closing: bool,
    temporarily_hidden: bool,
    elapsed: Duration,
) -> bool {
    allowed && !closing && !temporarily_hidden && elapsed >= BLUR_GRACE_PERIOD
}

#[cfg(test)]
#[test]
fn clipboard_blur_close_preserves_temporarily_hidden_window() {
    assert!(should_close_on_blur(true, false, false, BLUR_GRACE_PERIOD));
    assert!(!should_close_on_blur(true, false, true, BLUR_GRACE_PERIOD));
    assert!(!should_close_on_blur(true, true, false, BLUR_GRACE_PERIOD));
    assert!(!should_close_on_blur(
        false,
        false,
        false,
        BLUR_GRACE_PERIOD
    ));
    assert!(!should_close_on_blur(true, false, false, Duration::ZERO));
}

fn compute_popup_bounds(work: Option<WindowAnchorRect>) -> Bounds<gpui_kit::Pixels> {
    if let Some(r) = work.filter(|r| r.w > 0.0 && r.h > 0.0) {
        let w = POPUP_WIDTH_DP.min((r.w - POPUP_MARGIN_DP * 2.0).max(320.0));
        let h = POPUP_HEIGHT_DP.min((r.h - POPUP_MARGIN_DP * 2.0).max(360.0));
        let x = r.x + (r.w - w) * 0.5;
        let y = r.y + (r.h - h) * 0.5;
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    } else {
        Bounds::new(
            point(px(160.0), px(120.0)),
            size(px(POPUP_WIDTH_DP), px(POPUP_HEIGHT_DP)),
        )
    }
}

/// Standalone popup window factory bound to [`CMD_CLIPBOARD_TOGGLE`].
pub struct ClipboardWindowFactory {
    service: Arc<ClipboardService>,
    open_window: Arc<Mutex<Option<AnyWindowHandle>>>,
    opening: Arc<AtomicBool>,
}

impl ClipboardWindowFactory {
    pub fn new(service: Arc<ClipboardService>) -> Self {
        Self {
            service,
            open_window: Arc::new(Mutex::new(None)),
            opening: Arc::new(AtomicBool::new(false)),
        }
    }

    fn try_close_existing(&self, cx: &mut App) -> bool {
        let existing = self.open_window.lock().take();
        if let Some(handle) = existing {
            return handle
                .update(cx, |_, window, _| {
                    window.remove_window();
                })
                .is_ok();
        }
        false
    }
}

impl WindowSlotFactory for ClipboardWindowFactory {
    fn command_id(&self) -> &str {
        CMD_CLIPBOARD_TOGGLE
    }

    fn extension_id(&self) -> &str {
        EXT_CLIPBOARD_ID
    }

    fn open(&self, _payload: Option<&str>, _cx: &mut App) -> Result<()> {
        Err(NianovaError::InvalidInput(
            "clipboard popup requires host window context".into(),
        ))
    }

    fn open_with_context(
        &self,
        _payload: Option<&str>,
        ctx: &WindowSlotContext,
        cx: &mut App,
    ) -> Result<()> {
        if self.try_close_existing(cx) {
            return Ok(());
        }
        if self
            .opening
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }

        let generation = self.service.ui_close_generation();
        let target_hwnd = ctx
            .ui
            .clipboard
            .as_ref()
            .and_then(|c| c.capture_foreground_window());
        let placement =
            ctx.window_actions
                .cursor_popup_placement(POPUP_WIDTH_DP, POPUP_HEIGHT_DP, cx);
        let (bounds, display_id, physical_bounds) = if let Some(p) = placement {
            (p.logical_bounds, p.display_id, Some(p.physical_bounds))
        } else {
            let work_rect = ctx.window_actions.active_monitor_bounds();
            let bounds = compute_popup_bounds(work_rect);
            let display_id = work_rect.and_then(|r| ctx.window_actions.display_id_for_rect(&r, cx));
            (bounds, display_id, None)
        };

        let options = WindowOptions {
            kind: WindowKind::PopUp,
            titlebar: None,
            focus: true,
            show: true,
            display_id,
            window_background: WindowBackgroundAppearance::Opaque,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };

        let service = Arc::clone(&self.service);
        let window_slot = Arc::clone(&self.open_window);
        let opening = Arc::clone(&self.opening);
        let window_actions = Arc::clone(&ctx.window_actions);
        let allow_blur_hide = ctx.allow_blur_hide;
        let hotkey_hint = ctx.hotkey_hint.clone();

        cx.spawn(async move |cx| {
            let task = cx.update(|cx| {
                let svc_view = Arc::clone(&service);
                let slot_view = Arc::clone(&window_slot);
                let actions_view = Arc::clone(&window_actions);
                let hint_view = hotkey_hint.clone();
                open_window(options, cx, move |window, cx| {
                    if let Some(phys) = physical_bounds {
                        actions_view.place_and_focus_window(window, phys, true, cx);
                    } else {
                        actions_view.force_foreground_window(window, cx);
                    }
                    let rounded_corners = actions_view.apply_window_corner_preference(
                        window,
                        WindowCornerPreference::Round,
                        cx,
                    );
                    cx.new(|cx| {
                        let mut view = ClipboardView::new(
                            svc_view,
                            slot_view,
                            target_hwnd,
                            allow_blur_hide,
                            hint_view,
                            window,
                            cx,
                        );
                        view.rounded_corners = rounded_corners;
                        view
                    })
                })
            });
            let opened = task.await;
            opening.store(false, Ordering::Release);
            match opened {
                Ok((handle, _)) => {
                    if generation != service.ui_close_generation() || !service.is_active() {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    } else {
                        *window_slot.lock() = Some(handle);
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "failed to open clipboard popup window");
                }
            }
        })
        .detach();

        Ok(())
    }

    fn close_window(&self, cx: &mut App) {
        let _ = self.try_close_existing(cx);
    }
}

const IMAGE_PREFETCH: usize = 8;
const MAX_IMAGE_TASKS: usize = 4;

fn thumbnail_range(count: usize, first: usize, last: usize) -> std::ops::Range<usize> {
    let start = first.saturating_sub(IMAGE_PREFETCH).min(count);
    let end = last.saturating_add(IMAGE_PREFETCH + 1).min(count);
    start..end.min(start.saturating_add(40))
}

/// Preserve click order across popup recreation and settings operations. Only the
/// final task is retained, and every disk write runs on the background executor.
#[derive(Default)]
struct ClipboardWrites(Option<Task<()>>);
impl Global for ClipboardWrites {}

fn enqueue_write<T: Send + 'static>(
    service: Arc<ClipboardService>,
    cx: &mut App,
    work: impl FnOnce(&ClipboardService) -> Result<T> + Send + 'static,
    done: impl FnOnce(Result<T>, &mut App) + 'static,
) {
    let generation = service.ui_close_generation();
    let previous = cx.default_global::<ClipboardWrites>().0.take();
    let task = cx.spawn(async move |cx| {
        if let Some(previous) = previous {
            previous.await;
        }
        let worker = Arc::clone(&service);
        let result = cx
            .background_executor()
            .spawn(async move {
                if !worker.is_active() || worker.ui_close_generation() != generation {
                    return None;
                }
                Some(work(&worker))
            })
            .await;
        if let Some(result) = result
            && service.ui_close_generation() == generation
        {
            cx.update(|cx| done(result, cx));
        }
    });
    cx.default_global::<ClipboardWrites>().0 = Some(task);
}

/// Interactive clipboard history popup surface.
pub struct ClipboardView {
    service: Arc<ClipboardService>,
    window_slot: Arc<Mutex<Option<AnyWindowHandle>>>,
    target_hwnd: Option<isize>,
    allow_blur_hide: bool,
    hotkey_hint: Option<String>,
    rounded_corners: bool,
    shown_at: Instant,
    last_version: u64,
    initial_close_gen: u64,
    input_state: Entity<InputState>,
    query: String,
    filter: ClipboardFilter,
    records: Vec<ClipboardRecord>,
    selected_idx: usize,
    scroll: ScrollHandle,
    expanded_id: Option<String>,
    expanded_text_cache: Option<(String, String)>,
    expanded_text_loading: Option<String>,
    expand_anim_gen: u64,
    loaded_preview_anim_gen: u64,
    filter_anim_gen: u64,
    image_cache: HashMap<String, Option<Arc<Image>>>,
    image_loading: HashSet<String>,
    closing: bool,
    _subscriptions: Vec<Subscription>,
}

impl ClipboardView {
    fn new(
        service: Arc<ClipboardService>,
        window_slot: Arc<Mutex<Option<AnyWindowHandle>>>,
        target_hwnd: Option<isize>,
        allow_blur_hide: bool,
        hotkey_hint: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input_state = cx.new(|cx| InputState::new(window, cx).placeholder("搜索剪切板历史"));
        input_state.update(cx, |state, cx| state.focus(window, cx));
        let input_for_frame = input_state.clone();
        window.on_next_frame(move |window, cx| {
            input_for_frame.update(cx, |state, cx| state.focus(window, cx));
        });

        let sub_input = cx.subscribe_in(
            &input_state,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.query = state.read(cx).value().to_string();
                    this.reset_selection();
                    this.refresh_records(cx);
                }
                InputEvent::PressEnter { .. } => {
                    this.activate_selected(window, cx);
                }
                _ => {}
            },
        );

        let sub_activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active()
                && should_close_on_blur(
                    this.allow_blur_hide,
                    this.closing,
                    is_hiding_windows_for_desktop_capture(cx),
                    this.shown_at.elapsed(),
                )
            {
                this.close_self(window, cx);
            }
        });

        let last_version = service.version();
        let initial_close_gen = service.ui_close_generation();
        let records = service.snapshot_records(ClipboardFilter::All, "");

        let weak = cx.entity().downgrade();
        let win_handle = window.window_handle();
        let svc_poll = Arc::clone(&service);
        cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor().timer(REFRESH_POLL_INTERVAL).await;
                let close_gen = svc_poll.ui_close_generation();
                let ver = svc_poll.version();
                let result = weak.update(cx, |this, cx| {
                    if this.closing {
                        return (false, false);
                    }
                    if close_gen != this.initial_close_gen {
                        this.closing = true;
                        let _ = this.window_slot.lock().take();
                        return (false, true);
                    }
                    if ver != this.last_version {
                        this.last_version = ver;
                        this.refresh_records(cx);
                    }
                    this.prefetch_visible_images(cx);
                    (true, false)
                });
                match result {
                    Ok((true, false)) => {}
                    Ok((_, true)) => {
                        let _ = win_handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                        break;
                    }
                    _ => break,
                }
            }
        })
        .detach();

        let close_slot = Arc::clone(&window_slot);
        window.on_window_should_close(cx, move |_, _| {
            close_slot.lock().take();
            true
        });
        let mut view = Self {
            service,
            window_slot,
            target_hwnd,
            allow_blur_hide,
            hotkey_hint,
            rounded_corners: false,
            shown_at: Instant::now(),
            last_version,
            initial_close_gen,
            input_state,
            query: String::new(),
            filter: ClipboardFilter::All,
            records,
            selected_idx: 0,
            scroll: ScrollHandle::new(),
            expanded_id: None,
            expanded_text_cache: None,
            expanded_text_loading: None,
            expand_anim_gen: 0,
            loaded_preview_anim_gen: 0,
            filter_anim_gen: 0,
            image_cache: HashMap::new(),
            image_loading: HashSet::new(),
            closing: false,
            _subscriptions: vec![sub_input, sub_activation],
        };
        cx.on_release(|view, cx| {
            for source in view.image_cache.values().flatten() {
                Arc::clone(source).release_asset(cx);
            }
        })
        .detach();
        view.prefetch_visible_images(cx);
        view
    }

    fn close_self(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.expanded_text_cache = None;
        self.expanded_text_loading = None;
        let _ = self.window_slot.lock().take();
        window.remove_window();
    }

    fn reset_selection(&mut self) {
        self.selected_idx = 0;
        self.expanded_id = None;
        self.expanded_text_cache = None;
        self.expanded_text_loading = None;
        self.scroll.set_offset(Default::default());
    }

    fn refresh_records(&mut self, cx: &mut Context<Self>) {
        self.last_version = self.service.version();
        self.records = self.service.snapshot_records(self.filter, &self.query);
        if self.records.is_empty() {
            self.selected_idx = 0;
            self.expanded_id = None;
        } else {
            self.selected_idx = self.selected_idx.min(self.records.len() - 1);
            if let Some(exp) = &self.expanded_id
                && !self.records.iter().any(|r| &r.id == exp)
            {
                self.expanded_id = None;
            }
        }
        self.prefetch_visible_images(cx);
        self.refresh_expanded_text(cx);
        cx.notify();
    }

    /// Loads full text for the expanded externalized-text record only; the cache never holds
    /// more than the single currently expanded record and is dropped on collapse or close.
    fn refresh_expanded_text(&mut self, cx: &mut Context<Self>) {
        let wanted = self.expanded_id.as_ref().and_then(|id| {
            self.records
                .iter()
                .find(|rec| &rec.id == id)
                .and_then(|rec| match &rec.kind {
                    ClipboardRecordKind::Text {
                        text_blob: Some(_), ..
                    } => Some((rec.id.clone(), rec.clone())),
                    _ => None,
                })
        });

        let Some((rec_id, rec)) = wanted else {
            self.expanded_text_cache = None;
            self.expanded_text_loading = None;
            return;
        };
        if self
            .expanded_text_cache
            .as_ref()
            .is_some_and(|(id, _)| id == &rec_id)
        {
            return;
        }
        self.expanded_text_cache = None;
        if self.expanded_text_loading.as_deref() == Some(rec_id.as_str()) {
            return;
        }
        self.expanded_text_loading = Some(rec_id.clone());
        let svc = Arc::clone(&self.service);
        cx.spawn(async move |this, cx| {
            let full_text = cx
                .background_executor()
                .spawn(async move { svc.read_full_text(&rec) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.expanded_text_loading.as_deref() == Some(rec_id.as_str()) {
                    view.expanded_text_loading = None;
                }
                if !view.closing
                    && view.expanded_id.as_deref() == Some(rec_id.as_str())
                    && let Some(text) = full_text
                {
                    view.expanded_text_cache = Some((rec_id, text));
                    view.loaded_preview_anim_gen += 1;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn prefetch_visible_images(&mut self, cx: &mut Context<Self>) {
        let range = thumbnail_range(
            self.records.len(),
            self.scroll.top_item(),
            self.scroll.bottom_item(),
        );
        let visible = self.records[range].iter();
        let expanded = self
            .expanded_id
            .as_ref()
            .and_then(|id| self.records.iter().find(|rec| &rec.id == id));
        let selected = self.records.get(self.selected_idx);
        let wanted = expanded
            .into_iter()
            .chain(selected)
            .chain(visible)
            .filter(|rec| matches!(rec.kind, ClipboardRecordKind::Image { .. }));
        let ids: HashSet<_> = wanted.clone().map(|rec| rec.id.as_str()).collect();
        self.image_cache.retain(|id, source| {
            if ids.contains(id.as_str()) {
                return true;
            }
            if let Some(source) = source {
                Arc::clone(source).release_asset(cx);
            }
            false
        });
        for rec in wanted {
            if self.image_loading.len() >= MAX_IMAGE_TASKS {
                break;
            }
            if self.image_cache.contains_key(&rec.id) || self.image_loading.contains(&rec.id) {
                continue;
            }
            self.image_loading.insert(rec.id.clone());
            let rec_clone = rec.clone();
            let svc = Arc::clone(&self.service);
            let rec_id = rec.id.clone();
            cx.spawn(async move |this, cx| {
                let raw_bytes = cx
                    .background_executor()
                    .spawn(async move { svc.read_preview_image(&rec_clone) })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.image_loading.remove(&rec_id);
                    if !view.closing && view.records.iter().any(|r| r.id == rec_id) {
                        let decoded = raw_bytes.map(|bytes| {
                            let image = Arc::new(Image::from_bytes(ImageFormat::Png, bytes));
                            image.claim_asset(cx);
                            image
                        });
                        if decoded.is_some() && view.expanded_id.as_deref() == Some(rec_id.as_str())
                        {
                            view.loaded_preview_anim_gen += 1;
                        }
                        view.image_cache.insert(rec_id, decoded);
                        view.prefetch_visible_images(cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn trigger_copy_or_paste(
        &mut self,
        record_id: String,
        paste: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.closing {
            return;
        }
        let svc = Arc::clone(&self.service);
        let notifier = svc.state.read().notifier.clone();
        let target_hwnd = self.target_hwnd;
        if paste && let Some(win) = window {
            self.close_self(win, cx);
        }
        enqueue_write(
            svc,
            cx,
            move |svc| svc.copy_or_paste_record(&record_id, paste, target_hwnd),
            move |result, _| {
                if let Err(err) = result {
                    tracing::warn!(error = %err, paste, "clipboard apply action failed");
                    if let Some(notifier) = notifier {
                        notifier.notify(&format!("剪切板操作失败：{err}"));
                    }
                }
            },
        );
    }

    fn activate_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rec) = self.records.get(self.selected_idx) else {
            return;
        };
        let paste = self.service.settings().paste_after_select;
        let rec_id = rec.id.clone();
        self.trigger_copy_or_paste(rec_id, paste, Some(window), cx);
    }

    fn delete_selected_if_empty(&mut self, cx: &mut Context<Self>) {
        if self.query.is_empty()
            && self.input_state.read(cx).value().is_empty()
            && let Some(id) = self.records.get(self.selected_idx).map(|r| r.id.clone())
        {
            cx.stop_propagation();
            self.delete_by_id(&id, cx);
        }
    }

    fn edit_record(
        &mut self,
        id: &str,
        action: fn(&ClipboardService, &str) -> Result<bool>,
        cx: &mut Context<Self>,
    ) {
        let id = id.to_owned();
        let weak = cx.weak_entity();
        let notifier = self.service.state.read().notifier.clone();
        enqueue_write(
            Arc::clone(&self.service),
            cx,
            move |svc| action(svc, &id),
            move |result, cx| {
                if let Err(err) = result
                    && let Some(notifier) = notifier
                {
                    notifier.notify(&format!("修改剪切板记录失败：{err}"));
                }
                let _ = weak.update(cx, |this, cx| this.refresh_records(cx));
            },
        );
    }

    fn toggle_pin_by_id(&mut self, record_id: &str, cx: &mut Context<Self>) {
        self.edit_record(record_id, ClipboardService::toggle_pin, cx);
    }

    fn delete_by_id(&mut self, record_id: &str, cx: &mut Context<Self>) {
        self.edit_record(record_id, ClipboardService::delete_record, cx);
    }
}

impl Render for ClipboardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let surface = theme.secondary;
        let tokens = design_tokens(cx);
        let (total_count, _, _) = self.service.stats();
        let paste_default = self.service.settings().paste_after_select;

        let mut filter_row = div().flex().items_center().gap_1p5().flex_wrap();
        for &filter in ClipboardFilter::all() {
            let selected = self.filter == filter;
            filter_row = filter_row.child(
                div()
                    .id(SharedString::from(format!(
                        "clip-filter-{}",
                        filter.label()
                    )))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.filter != filter {
                            this.filter_anim_gen += 1;
                        }
                        this.filter = filter;
                        this.reset_selection();
                        this.refresh_records(cx);
                    }))
                    .child(chip(filter.label(), selected, cx)),
            );
        }

        let mut list_content = div()
            .id("clipboard-history-scroll")
            .size_full()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .overflow_y_scroll()
            .track_scroll(&self.scroll);
        if self.records.is_empty() {
            let title = if self.query.trim().is_empty() {
                "暂无剪切板记录"
            } else {
                "未找到匹配记录"
            };
            let desc = if self.query.trim().is_empty() {
                "复制文本、图片或文件后将自动出现在这里"
            } else {
                "尝试更换关键词或切换筛选标签"
            };
            list_content = list_content.child(
                div()
                    .w_full()
                    .py_10()
                    .flex()
                    .justify_center()
                    .child(empty_state(title, desc)),
            );
        } else {
            for (idx, rec) in self.records.iter().enumerate() {
                let is_selected = idx == self.selected_idx;
                let is_expanded = self.expanded_id.as_deref() == Some(rec.id.as_str());
                let rec_id = rec.id.clone();
                let rec_id_click = rec_id.clone();
                let rec_id_paste = rec_id.clone();
                let rec_id_copy = rec_id.clone();
                let rec_id_pin = rec_id.clone();
                let rec_id_del = rec_id.clone();
                let time_label = format_short_time(rec.updated_at);
                let meta_label = rec.kind.detail_meta();
                let summary = rec.kind.summary(88);
                let kind_label = rec.kind.kind_label();
                let cached_img = self.image_cache.get(&rec.id).cloned().flatten();

                let mut header = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(status_badge(kind_label, cx))
                            .when(rec.pinned, |el| el.child(chip("已固定", true, cx))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new(meta_label)
                                    .id(SharedString::from(format!("clip-meta-{rec_id}")))
                                    .text_xs()
                                    .text_color(muted),
                            )
                            .child(
                                Label::new(time_label)
                                    .id(SharedString::from(format!("clip-time-{rec_id}")))
                                    .text_xs()
                                    .text_color(muted),
                            ),
                    );

                if let ClipboardRecordKind::Image { .. } = &rec.kind
                    && let Some(src) = cached_img.clone()
                    && !is_expanded
                {
                    header = div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            img(src)
                                .id(SharedString::from(format!("clip-thumb-{rec_id}")))
                                .w(px(56.0))
                                .h(px(40.0))
                                .rounded(px(6.0))
                                .object_fit(ObjectFit::Contain)
                                .with_fallback({
                                    let fb_id = format!("clip-thumb-fb-{rec_id}");
                                    move || {
                                        Label::new("图片")
                                            .id(SharedString::from(fb_id.clone()))
                                            .text_xs()
                                            .text_color(muted)
                                            .into_any_element()
                                    }
                                }),
                        )
                        .child(div().flex_1().min_w_0().child(header));
                }

                let mut body = div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(header)
                    .child(
                        Label::new(summary)
                            .id(SharedString::from(format!("clip-summary-{rec_id}")))
                            .text_sm()
                            .text_color(fg)
                            .whitespace_normal(),
                    );

                if is_expanded {
                    let mut details = div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .overflow_hidden()
                        .child(separator());
                    match &rec.kind {
                        ClipboardRecordKind::Text {
                            text, text_blob, ..
                        } => {
                            let loaded_text = if text_blob.is_some() {
                                self.expanded_text_cache.as_ref().and_then(|(id, full)| {
                                    if id == &rec.id {
                                        Some(full.as_str())
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                Some(text.as_str())
                            };
                            if let Some(full) = loaded_text {
                                let preview_text = if full.chars().count() > 2000 {
                                    let head: String = full.chars().take(2000).collect();
                                    format!("{head}\n…")
                                } else {
                                    full.to_owned()
                                };
                                details = details.child(
                                    div()
                                        .w_full()
                                        .max_h(px(180.0))
                                        .overflow_hidden()
                                        .p_2()
                                        .rounded(px(8.0))
                                        .bg(surface)
                                        .child(
                                            Label::new(preview_text)
                                                .id(SharedString::from(format!(
                                                    "clip-fulltext-{rec_id}"
                                                )))
                                                .text_xs()
                                                .text_color(fg)
                                                .whitespace_normal(),
                                        )
                                        .with_animation(
                                            SharedString::from(format!(
                                                "clip-loaded-text-anim-{rec_id}-{}",
                                                self.loaded_preview_anim_gen
                                            )),
                                            Animation::new(MOTION_FAST)
                                                .with_easing(ease_out_quint()),
                                            |el, delta| el.opacity(delta),
                                        ),
                                );
                            } else {
                                let is_loading =
                                    self.expanded_text_loading.as_deref() == Some(rec_id.as_str());
                                let placeholder = if is_loading {
                                    "正在加载完整文本…".to_owned()
                                } else {
                                    format!("{text}\n…（完整文本读取失败，仅显示预览）")
                                };
                                details = details.child(
                                    div()
                                        .w_full()
                                        .max_h(px(180.0))
                                        .overflow_hidden()
                                        .p_2()
                                        .rounded(px(8.0))
                                        .bg(surface)
                                        .child(
                                            Label::new(placeholder)
                                                .id(SharedString::from(format!(
                                                    "clip-fulltext-{rec_id}"
                                                )))
                                                .text_xs()
                                                .text_color(if is_loading { muted } else { fg })
                                                .whitespace_normal(),
                                        ),
                                );
                            }
                        }
                        ClipboardRecordKind::Image { .. } => {
                            if let Some(src) = cached_img {
                                details = details.child(
                                    div()
                                        .w_full()
                                        .h(px(180.0))
                                        .rounded(px(8.0))
                                        .bg(surface)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .overflow_hidden()
                                        .child(
                                            img(src)
                                                .id(SharedString::from(format!(
                                                    "clip-preview-{rec_id}"
                                                )))
                                                .max_w_full()
                                                .max_h_full()
                                                .object_fit(ObjectFit::Contain)
                                                .with_fallback({
                                                    let fb_id = format!("clip-preview-fb-{rec_id}");
                                                    move || {
                                                        Label::new("图片预览不可用")
                                                            .id(SharedString::from(fb_id.clone()))
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .into_any_element()
                                                    }
                                                }),
                                        )
                                        .with_animation(
                                            SharedString::from(format!(
                                                "clip-loaded-img-anim-{rec_id}-{}",
                                                self.loaded_preview_anim_gen
                                            )),
                                            Animation::new(MOTION_FAST)
                                                .with_easing(ease_out_quint()),
                                            |el, delta| el.opacity(delta),
                                        ),
                                );
                            } else {
                                details = details.child(
                                    Label::new(if self.image_cache.contains_key(&rec_id) {
                                        "图片预览不可用"
                                    } else {
                                        "正在加载图片预览…"
                                    })
                                    .id(SharedString::from(format!("clip-img-loading-{rec_id}")))
                                    .text_xs()
                                    .text_color(muted),
                                );
                            }
                        }
                        ClipboardRecordKind::Files { paths } => {
                            let mut file_list = div().w_full().flex().flex_col().gap_1();
                            for (fi, path) in paths.iter().take(12).enumerate() {
                                file_list = file_list.child(
                                    Label::new(path.clone())
                                        .id(SharedString::from(format!("clip-file-{rec_id}-{fi}")))
                                        .text_xs()
                                        .text_color(muted)
                                        .whitespace_normal(),
                                );
                            }
                            if paths.len() > 12 {
                                file_list = file_list.child(
                                    Label::new(format!("… 其余 {} 个项目", paths.len() - 12))
                                        .id(SharedString::from(format!("clip-file-more-{rec_id}")))
                                        .text_xs()
                                        .text_color(muted),
                                );
                            }
                            details = details.child(file_list);
                        }
                    }

                    let pin_label = if rec.pinned { "取消固定" } else { "固定" };
                    details = details.child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pt_1()
                            .child(
                                primary_button(
                                    SharedString::from(format!("clip-act-paste-{rec_id}")),
                                    "粘贴",
                                    cx,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.trigger_copy_or_paste(
                                            rec_id_paste.clone(),
                                            true,
                                            Some(window),
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                tonal_button(
                                    SharedString::from(format!("clip-act-copy-{rec_id}")),
                                    "复制",
                                    cx,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.trigger_copy_or_paste(
                                            rec_id_copy.clone(),
                                            false,
                                            None,
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                secondary_button(
                                    SharedString::from(format!("clip-act-pin-{rec_id}")),
                                    pin_label,
                                    cx,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_pin_by_id(&rec_id_pin, cx);
                                    },
                                )),
                            )
                            .child(
                                danger_button(
                                    SharedString::from(format!("clip-act-del-{rec_id}")),
                                    "删除",
                                    cx,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.delete_by_id(&rec_id_del, cx);
                                    },
                                )),
                            ),
                    );
                    body = body.child(details.with_animation(
                        SharedString::from(format!(
                            "clip-expand-anim-{rec_id}-{}",
                            self.expand_anim_gen
                        )),
                        Animation::new(MOTION_NORMAL).with_easing(ease_out_quint()),
                        |el, delta| {
                            let el = el.opacity(delta).pt(px((1.0 - delta) * 4.0));
                            if delta >= 1.0 {
                                el
                            } else {
                                el.max_h(px(560.0 * delta.max(0.01)))
                            }
                        },
                    ));
                }

                let card_id = SharedString::from(format!("clip-card-{rec_id}"));
                let card = if is_selected || is_expanded {
                    outlined_card(cx).id(card_id)
                } else {
                    surface_card(cx).id(card_id)
                };

                list_content = list_content.child(
                    div()
                        .id(SharedString::from(format!("clip-row-{rec_id}")))
                        .flex_none()
                        .w_full()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_idx = idx;
                            if this.expanded_id.as_deref() == Some(rec_id_click.as_str()) {
                                this.expanded_id = None;
                            } else {
                                this.expanded_id = Some(rec_id_click.clone());
                                this.expand_anim_gen += 1;
                                this.prefetch_visible_images(cx);
                            }
                            this.refresh_expanded_text(cx);
                            cx.notify();
                        }))
                        .child(card.child(body)),
                );
            }
        }

        let footer_action = if paste_default {
            "Enter 粘贴"
        } else {
            "Enter 复制"
        };

        div()
            .id("clipboard-popup-root")
            .role(Role::Group)
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .when(self.rounded_corners, |el| {
                el.rounded(px(design_tokens(cx).window_radius))
            })
            // GPUI dispatches Input actions before raw key handlers. Preserve text
            // editing while filtering and handle Enter only via PressEnter.
            .capture_action(
                cx.listener(|this, _: &Delete, _, cx| this.delete_selected_if_empty(cx)),
            )
            .capture_action(
                cx.listener(|this, _: &DeleteToNextWordEnd, _, cx| {
                    this.delete_selected_if_empty(cx)
                }),
            )
            .capture_action(cx.listener(|this, _: &CopyInput, _, cx| {
                if this.query.is_empty()
                    && let Some(rec) = this.records.get(this.selected_idx)
                {
                    cx.stop_propagation();
                    this.trigger_copy_or_paste(rec.id.clone(), false, None, cx);
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let ctrl = ev.keystroke.modifiers.control;
                match key {
                    "escape" => {
                        if this.expanded_id.is_some() {
                            this.expanded_id = None;
                            this.refresh_expanded_text(cx);
                            cx.notify();
                        } else if !this.query.is_empty() {
                            this.query.clear();
                            this.input_state
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.refresh_records(cx);
                        } else {
                            this.close_self(window, cx);
                        }
                    }
                    "up" => {
                        if this.selected_idx > 0 {
                            this.selected_idx -= 1;
                            this.scroll.scroll_to_item(this.selected_idx);
                            this.prefetch_visible_images(cx);
                            cx.notify();
                        }
                    }
                    "down" => {
                        if this.selected_idx + 1 < this.records.len() {
                            this.selected_idx += 1;
                            this.scroll.scroll_to_item(this.selected_idx);
                            this.prefetch_visible_images(cx);
                            cx.notify();
                        }
                    }
                    "p" if ctrl => {
                        if let Some(rec) = this.records.get(this.selected_idx).cloned() {
                            this.toggle_pin_by_id(&rec.id, cx);
                        }
                    }
                    _ => {}
                }
            }))
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_shrink_0()
                            .w_full()
                            .px_4()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .border_b_1()
                            .border_color(border)
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .h(px(38.0))
                                            .px_3()
                                            .rounded(px(tokens.input_radius))
                                            .bg(surface)
                                            .border_1()
                                            .border_color(border)
                                            .flex()
                                            .items_center()
                                            .child(
                                                Input::new(&self.input_state)
                                                    .appearance(false)
                                                    .bordered(false)
                                                    .cleanable(true),
                                            ),
                                    )
                                    .child(status_badge(format!("{total_count} 条"), cx)),
                            )
                            .child(filter_row),
                    )
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .child(
                                list_content
                                    .vertical_scrollbar(&self.scroll)
                                    .with_animation(
                                        SharedString::from(format!(
                                            "clipboard-filter-anim-{}",
                                            self.filter_anim_gen
                                        )),
                                        Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                                        |el, delta| {
                                            el.opacity(0.75 + 0.25 * delta)
                                                .pt(px((1.0 - delta) * 4.0))
                                        },
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w_full()
                            .px_4()
                            .py_2()
                            .border_t_1()
                            .border_color(border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(kbd(footer_action))
                                    .child(kbd("Ctrl+P 固定"))
                                    .child(kbd("Esc 关闭")),
                            )
                            .child(
                                Label::new(
                                    self.hotkey_hint
                                        .clone()
                                        .unwrap_or_else(|| "未绑定".to_owned()),
                                )
                                .id("clipboard-footer-hotkey")
                                .text_xs()
                                .text_color(muted),
                            ),
                    )
                    .with_animation(
                        "clipboard-popup-enter-anim",
                        Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()),
                        |el, delta| el.opacity(0.88 + 0.12 * delta).mt(px((1.0 - delta) * 6.0)),
                    ),
            )
    }
}

/// Plugin-owned settings panel for `official.clipboard`.
pub struct ClipboardSettingsPanel {
    service: Arc<ClipboardService>,
    confirm_clear: Arc<AtomicBool>,
}

impl ClipboardSettingsPanel {
    pub fn new(service: Arc<ClipboardService>) -> Self {
        Self {
            service,
            confirm_clear: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn persist_settings(
    service: &Arc<ClipboardService>,
    ctx: &ExtensionUiContext,
    cx: &mut App,
    edit: impl FnOnce(&mut ClipboardSettings) + Send + 'static,
) {
    let ctx = ctx.clone();
    let storage = Arc::clone(&ctx.storage);
    let applied = Arc::clone(service);
    enqueue_write(
        Arc::clone(service),
        cx,
        move |svc| {
            // Apply a field delta to the most recently committed values. Consecutive
            // clicks can arrive before GPUI has rendered the previous settings change.
            svc.update_settings(storage.as_ref(), edit)
        },
        move |result, cx| {
            if let Err(err) = result {
                if let Some(notifier) = &ctx.notifier {
                    notifier.notify(&format!("保存剪切板设置失败：{err}"));
                }
            } else {
                applied.settings_applied.store(true, Ordering::Release);
                ctx.notify_settings_changed(cx);
                applied.settings_applied.store(false, Ordering::Release);
            }
            cx.refresh_windows();
        },
    );
}

impl SettingsPanelFactory for ClipboardSettingsPanel {
    fn extension_id(&self) -> &str {
        EXT_CLIPBOARD_ID
    }

    fn render_panel(
        &self,
        ctx: &ExtensionUiContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let settings = self.service.settings();
        let (total, pinned, used_bytes) = self.service.stats();
        let max_bytes = settings.max_storage_bytes().max(1);
        let pct = ((used_bytes as f64 / max_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32;
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;

        let mut items_presets = div().flex().items_center().gap_1p5();
        for &preset in MAX_ITEMS_PRESETS {
            let ctx_c = ctx.clone();
            let svc = Arc::clone(&self.service);
            items_presets = items_presets.child(
                div()
                    .id(SharedString::from(format!("clip-set-items-{preset}")))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        persist_settings(&svc, &ctx_c, cx, move |s| s.max_items = preset);
                    })
                    .child(chip(
                        format!("{preset} 条"),
                        settings.max_items == preset,
                        cx,
                    )),
            );
        }

        let mut storage_presets = div().flex().items_center().gap_1p5();
        for &preset in MAX_STORAGE_MB_PRESETS {
            let ctx_c = ctx.clone();
            let svc = Arc::clone(&self.service);
            storage_presets = storage_presets.child(
                div()
                    .id(SharedString::from(format!("clip-set-storage-{preset}")))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        persist_settings(&svc, &ctx_c, cx, move |s| s.max_storage_mb = preset);
                    })
                    .child(chip(
                        format!("{preset} MB"),
                        settings.max_storage_mb == preset,
                        cx,
                    )),
            );
        }

        let mut image_presets = div().flex().items_center().gap_1p5();
        for &preset in MAX_IMAGE_MB_PRESETS {
            let ctx_c = ctx.clone();
            let svc = Arc::clone(&self.service);
            image_presets = image_presets.child(
                div()
                    .id(SharedString::from(format!("clip-set-image-{preset}")))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        persist_settings(&svc, &ctx_c, cx, move |s| s.max_image_mb = preset);
                    })
                    .child(chip(
                        format!("{preset} MB"),
                        settings.max_image_mb == preset,
                        cx,
                    )),
            );
        }

        let ctx_paste = ctx.clone();
        let svc = Arc::clone(&self.service);
        let paste_switch = Switch::new("clip-set-paste-switch")
            .checked(settings.paste_after_select)
            .on_change(move |checked: &bool, _, cx| {
                let checked = *checked;
                persist_settings(&svc, &ctx_paste, cx, move |s| {
                    s.paste_after_select = checked
                });
            });

        let ctx_dedup = ctx.clone();
        let svc = Arc::clone(&self.service);
        let dedup_switch = Switch::new("clip-set-dedup-switch")
            .checked(settings.dedup_update_time)
            .on_change(move |checked: &bool, _, cx| {
                let checked = *checked;
                persist_settings(&svc, &ctx_dedup, cx, move |s| s.dedup_update_time = checked);
            });

        let confirming = self.confirm_clear.load(Ordering::Acquire);
        let unpinned_count = total.saturating_sub(pinned);
        let clear_control = if confirming {
            let confirm_flag = Arc::clone(&self.confirm_clear);
            let confirm_flag_cancel = Arc::clone(&self.confirm_clear);
            let svc_clear = Arc::clone(&self.service);
            let ctx_clear = ctx.clone();
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    danger_button("clip-clear-confirm", "确认清空", cx).on_click(
                        move |_, _, cx| {
                            confirm_flag.store(false, Ordering::Release);
                            let notifier = ctx_clear.notifier.clone();
                            enqueue_write(
                                Arc::clone(&svc_clear),
                                cx,
                                ClipboardService::clear_unpinned,
                                move |result, cx| {
                                    if let Some(notifier) = notifier {
                                        let message = match result {
                                            Ok(removed) => {
                                                format!("已清空 {removed} 条未固定剪切板记录")
                                            }
                                            Err(err) => format!("清空失败：{err}"),
                                        };
                                        notifier.notify(&message);
                                    }
                                    cx.refresh_windows();
                                },
                            );
                            cx.refresh_windows();
                        },
                    ),
                )
                .child(secondary_button("clip-clear-cancel", "取消", cx).on_click(
                    move |_, _, cx| {
                        confirm_flag_cancel.store(false, Ordering::Release);
                        cx.refresh_windows();
                    },
                ))
                .with_animation(
                    "clip-clear-confirm-anim",
                    Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                    |el, delta| el.opacity(delta),
                )
                .into_any_element()
        } else {
            let confirm_flag = Arc::clone(&self.confirm_clear);
            secondary_button("clip-clear-trigger", "清空未固定历史", cx)
                .disabled(unpinned_count == 0)
                .on_click(move |_, _, cx| {
                    confirm_flag.store(true, Ordering::Release);
                    cx.refresh_windows();
                })
                .into_any_element()
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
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
                                Label::new(format!("当前 {total} 条 · 已固定 {pinned} 条"))
                                    .id("clip-stats-count")
                                    .text_sm()
                                    .font_medium()
                                    .text_color(fg),
                            )
                            .child(
                                Label::new(format!(
                                    "{} / {} MB",
                                    format_bytes(used_bytes),
                                    settings.max_storage_mb
                                ))
                                .id("clip-stats-bytes")
                                .text_xs()
                                .text_color(muted),
                            ),
                    )
                    .child(progress_bar("clipboard-storage-progress", pct)),
            )
            .child(separator())
            .child(setting_row(
                "clip-row-max-items",
                "最大历史条数",
                Some(SharedString::from("超出时仅淘汰最早的未固定记录")),
                items_presets,
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "clip-row-max-storage",
                "总存储上限",
                Some(SharedString::from("包含历史文本与图片原图占用")),
                storage_presets,
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "clip-row-max-image",
                "单图上限",
                Some(SharedString::from("超过此体积的图片将自动跳过不入库")),
                image_presets,
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "clip-row-paste",
                "选中后自动粘贴",
                Some(SharedString::from("按下回车后关闭面板并粘贴至先前窗口")),
                paste_switch,
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "clip-row-sensitive",
                "剪贴板隐私保护",
                Some(SharedString::from(
                    "带有系统隐私标记的内容不会保存到历史记录",
                )),
                status_badge("始终开启", cx),
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "clip-row-dedup-time",
                "重复复制更新时间戳",
                Some(SharedString::from("再次复制相同内容时将其置顶到最新位置")),
                dedup_switch,
                cx,
            ))
            .child(separator())
            .child(setting_row(
                "clip-row-clear",
                "清空历史记录",
                Some(SharedString::from("保留已收藏固定的记录及其图片文件")),
                clear_control,
                cx,
            ))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::thumbnail_range;

    #[test]
    fn thumbnails_follow_the_viewport_and_remain_bounded_after_filtering() {
        assert!(thumbnail_range(500, 58, 66).contains(&60));
        assert_eq!(thumbnail_range(2, 58, 66), 2..2);
        assert!(thumbnail_range(500, 498, 499).contains(&499));
        assert!(thumbnail_range(500, 0, 499).len() <= 40);
        assert!(thumbnail_range(0, 0, 0).is_empty());
    }
}
