//! Single-instance Quick/Full search window with 280ms bounds animation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::search_session::{
    FullSearchSession, SearchRow, assemble_quick_results, collect_provider_groups, indexed_rows,
    merge_ranked_by_score, resolve_selected_row_index, result_key,
    should_animate_results_transition, should_auto_research_on_index_status, source_changed,
    strip_trailing_bottom_rows,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, VirtualListScrollHandle,
    input::{Input, InputEvent, InputState},
    label::Label,
    menu::{PopupMenu, PopupMenuItem},
    scroll::ScrollableElement as _,
    status_bar::StatusBar,
    text::TextView,
    v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use nianova_core::{
    CMD_FILE_DELETE, CMD_FILE_OPEN, CMD_FILE_RENAME, CMD_FILE_REVEAL, CMD_SEARCH_TOGGLE,
};
use nianova_ext_sdk::{
    ChunkedTextSource, FileCategory, FileEntry, HostCapability, PreviewContent,
    PreviewProviderInfo, ResolvedContextAction, SearchQuery, TextChunk,
};
use nianova_index::browse::{BrowseError, SearchRevision};
use nianova_index::client::{HybridIndexEngine, RankedQuery};
use nianova_index::ranked_page::RankedPageRequest;
use nianova_index::ranking::{RankingContext, UsageStats};
use nianova_index::{CategoryCounts, IndexStats};
use nianova_platform::{
    PhysRect, PlatformWindow, PlatformWindowShim as _, WindowCornerStyle, compute_search_rects,
};
use nianova_ui_sdk::is_hiding_windows_for_desktop_capture;

use crate::assets::{claim_image, image_source_from_png_bytes, release_image};
use crate::design::{
    MOTION_FAST, MOTION_NORMAL, MOTION_PULSE, chip, design_tokens, empty_state, file_icon_tile,
    ghost_button, kbd, plugin_icon_tile, primary_button, progress_bar, separator, tonal_button,
};
use crate::format::{format_bytes, format_timestamp, truncate_middle_path};
use crate::runtime::{
    AppServices, HOTKEY_OCCUPIED_STATUS_MSG, MruUsageCache, SHELL_APP_ACTION_COPY_AUMID,
    SHELL_APP_ACTION_COPY_PATH, SHELL_APP_ACTION_OPEN, SHELL_APP_ACTION_REVEAL,
    SHELL_APP_ACTION_RUN_AS_ADMIN, SearchMode, UiController,
};

pub const ANIM_DURATION: Duration = Duration::from_millis(280);
/// Ignore transient deactivation bounces immediately after showing a popup window.
const BLUR_GRACE_PERIOD: Duration = Duration::from_millis(250);
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(30);
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(60);
fn ranking_context(
    storage: &dyn nianova_store::AppStorage,
    engine: &HybridIndexEngine,
    mru_cache: &MruUsageCache,
) -> RankingContext {
    let usage = mru_cache
        .candidates(storage)
        .iter()
        .filter_map(|row| {
            let path = if let Some(volume) = &row.volume_key {
                engine
                    .resolve_volume_path(volume, &row.key_path)?
                    .to_string_lossy()
                    .into_owned()
            } else {
                if engine.volume_path_key(Path::new(&row.path)).is_some() {
                    return None;
                }
                row.path.clone()
            };
            let key = path.replace('\\', "/");
            let key = key.to_lowercase();
            Some((
                key,
                UsageStats {
                    open_count: row.open_count,
                    last_opened_at_ms: Some(row.last_opened_at),
                },
            ))
        })
        .collect();
    RankingContext {
        now_ms: chrono::Utc::now().timestamp_millis(),
        usage,
    }
}

const QUICK_RESULT_LIMIT: usize = 50;
const MAX_PREVIEW_TEXT_BYTES: usize = 32 * 1024;
pub(crate) const STREAM_CHUNK_BYTES: usize = 32 * 1024;
pub(crate) const MAX_RESIDENT_CHUNKS: usize = 4;
const RESULT_ROW_HEIGHT: f32 = 58.0;
const APP_ICON_CACHE_MAX_ENTRIES: usize = 96;
const APP_ICON_CACHE_HIDDEN_LIMIT: usize = 32;
const APP_ICON_SIZE_PX: u32 = 64;

pub(crate) fn compute_result_row_height(font_size_px: f32) -> f32 {
    (RESULT_ROW_HEIGHT * (font_size_px / 14.0).max(1.0)).round()
}

pub(crate) fn effective_category(mode: SearchMode, full_category: FileCategory) -> FileCategory {
    match mode {
        SearchMode::Quick => FileCategory::All,
        SearchMode::Full => full_category,
    }
}

pub(crate) fn should_auto_clear_query(
    hidden_elapsed: Option<Duration>,
    configured_secs: Option<u32>,
    has_state_to_clear: bool,
) -> bool {
    if !has_state_to_clear {
        return false;
    }
    match (hidden_elapsed, configured_secs) {
        (Some(_), Some(0)) => true,
        (Some(elapsed), Some(secs)) => elapsed >= Duration::from_secs(u64::from(secs)),
        _ => false,
    }
}

/// Returns `true` when a hidden search window should be destroyed to release render caches.
///
/// Unlike `should_auto_clear_query`, destruction does not depend on query/category state.
/// Idle scheduling is now owned globally by `UiController`; kept for unit tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn should_destroy_search_window_on_idle(
    hidden_elapsed: Option<Duration>,
    configured_secs: Option<u32>,
    smoke_mode: bool,
) -> bool {
    if smoke_mode {
        return false;
    }
    match (hidden_elapsed, configured_secs) {
        (Some(elapsed), Some(secs)) => elapsed >= Duration::from_secs(u64::from(secs)),
        _ => false,
    }
}

pub(crate) fn should_extract_shell_icon(entry: &FileEntry) -> bool {
    if entry.is_dir {
        return false;
    }
    if entry.category == FileCategory::App {
        return true;
    }
    let ext = entry
        .extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "exe" | "lnk" | "url" | "msi" | "cpl" | "msc" | "appref-ms"
    )
}

pub(crate) fn shell_app_aumid_from_item(item: &nianova_ext_sdk::SearchResultItem) -> Option<&str> {
    if item.file_entry.is_some() || item.command_id.is_some() {
        return None;
    }
    item.id
        .strip_prefix("shell-app:")
        .map(str::trim)
        .filter(|aumid| !aumid.is_empty())
}

/// Groups resolved context actions by owning plugin while preserving encounter order.
pub(crate) fn group_actions_by_extension(
    actions: Vec<ResolvedContextAction>,
) -> Vec<(String, Vec<ResolvedContextAction>)> {
    let mut groups: Vec<(String, String, Vec<ResolvedContextAction>)> = Vec::new();
    for item in actions {
        if let Some((_, _, list)) = groups
            .iter_mut()
            .find(|(ext_id, _, _)| ext_id == &item.extension_id)
        {
            list.push(item);
        } else {
            groups.push((
                item.extension_id.clone(),
                item.extension_name.clone(),
                vec![item],
            ));
        }
    }
    groups
        .into_iter()
        .map(|(_, ext_name, list)| (ext_name, list))
        .collect()
}

/// Pure sliding-window push helper capping resident chunks at `max_chunks`.
pub(crate) fn push_sliding_chunk(
    chunks: &mut VecDeque<TextChunk>,
    chunk: TextChunk,
    max_chunks: usize,
) -> bool {
    chunks.push_back(chunk);
    let mut dropped = false;
    while chunks.len() > max_chunks {
        chunks.pop_front();
        dropped = true;
    }
    dropped
}

struct TextStreamState {
    source: Arc<dyn ChunkedTextSource>,
    chunks: VecDeque<TextChunk>,
    loading_next: bool,
    dropped_prefix: bool,
    total_size: u64,
    language: Option<String>,
}

impl TextStreamState {
    fn new(source: Arc<dyn ChunkedTextSource>, first_chunk: TextChunk) -> Self {
        let total_size = first_chunk.total_size.max(source.total_size());
        let language = source.language().map(str::to_owned);
        let mut chunks = VecDeque::with_capacity(MAX_RESIDENT_CHUNKS);
        let dropped_prefix = push_sliding_chunk(&mut chunks, first_chunk, MAX_RESIDENT_CHUNKS);
        Self {
            source,
            chunks,
            loading_next: false,
            dropped_prefix,
            total_size,
            language,
        }
    }

    fn push_chunk(&mut self, chunk: TextChunk) {
        self.total_size = self.total_size.max(chunk.total_size);
        if push_sliding_chunk(&mut self.chunks, chunk, MAX_RESIDENT_CHUNKS) {
            self.dropped_prefix = true;
        }
    }

    fn first_offset(&self) -> u64 {
        self.chunks.front().map_or(0, |c| c.start_offset)
    }

    fn loaded_end(&self) -> u64 {
        self.chunks.back().map_or(0, |c| c.next_offset)
    }

    fn is_eof(&self) -> bool {
        self.chunks.back().is_some_and(|c| c.eof)
    }
}

enum PreviewLoadResult {
    None,
    Custom(String),
    Static(PreviewContent),
    Stream {
        source: Arc<dyn ChunkedTextSource>,
        first_chunk: TextChunk,
    },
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
        .has_capability(HostCapability::PreviewPanel)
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

/// A popup menu can outlive its originating row. Guard every action with the
/// generation that published the row, including during input debounce.
#[derive(Default)]
struct ResultGeneration {
    requested: u64,
    published: Option<u64>,
}

impl ResultGeneration {
    fn request(&mut self, generation: u64) {
        self.requested = generation;
        self.published = None;
    }

    fn publish(&mut self, generation: u64) -> bool {
        if self.requested != generation {
            return false;
        }
        self.published = Some(generation);
        true
    }

    fn accepts(&self, generation: u64) -> bool {
        self.published == Some(generation)
    }
}

/// Hosted context menu owned by `SearchView` so its deferred popup layer can animate.
struct ActiveContextMenu {
    generation: u64,
    position: Point<Pixels>,
    menu: Entity<PopupMenu>,
    _dismiss_sub: Subscription,
}

#[derive(Clone)]
enum ResultContextMenuTarget {
    File(FileEntry),
    Shell {
        key: String,
    },
    Command {
        secondary_actions: Vec<nianova_ext_sdk::SearchResultAction>,
        command_id: Option<String>,
        payload: Option<String>,
    },
    None,
}

/// Dual-mode search view sharing one `Entity<SearchView>` across Quick and Full modes.
pub struct SearchView {
    controller: UiController,
    hwnd: Option<isize>,
    rounded_corners: bool,
    mode: SearchMode,
    input_state: Entity<InputState>,
    rename_input_state: Entity<InputState>,
    rename_target: Option<FileEntry>,
    query_text: String,
    selected_category: FileCategory,
    results: Vec<SearchRow>,
    results_query: String,
    results_category: FileCategory,
    result_row_height: f32,
    result_item_sizes: Rc<Vec<Size<Pixels>>>,
    category_counts: CategoryCounts,
    index_stats: IndexStats,
    source_revision: SearchRevision,
    selected_idx: usize,
    hovered_idx: Option<usize>,
    result_scroll: VirtualListScrollHandle,
    show_sidebar: bool,
    show_preview: bool,
    preview_active: bool,
    hotkey_hint: String,
    active_custom_preview_id: Option<String>,
    preview_content: Option<PreviewContent>,
    cached_preview_image: Option<ImageSource>,
    app_icon_cache: HashMap<String, Option<ImageSource>>,
    app_icon_order: VecDeque<String>,
    app_icon_inflight: HashSet<String>,
    text_stream: Option<TextStreamState>,
    preview_error: Option<String>,
    query_gen: ResultGeneration,
    show_loading_indicator: bool,
    results_anim_gen: u64,
    last_results_publish: Option<Instant>,
    active_context_menu: Option<ActiveContextMenu>,
    context_menu_gen: u64,
    show_anim_gen: u64,
    mode_anim_gen: u64,
    browse: FullSearchSession,
    latest_query_gen: Arc<AtomicU64>,
    preview_gen: u64,
    latest_preview_gen: Arc<AtomicU64>,
    status_message: Option<String>,
    anim: Option<AnimState>,
    anim_gen: u64,
    allow_blur_hide: bool,
    visible: bool,
    shown_at: Instant,
    scan_poll_scheduled: bool,
    window_handle: AnyWindowHandle,
    hidden_at: Option<Instant>,
    suppress_input_change_search: bool,
    _subscriptions: Vec<Subscription>,
}

impl SearchView {
    pub fn new(
        controller: UiController,
        initial_mode: SearchMode,
        initial_target_phys: PhysRect,
        window: &mut Window,
        cx: &mut Context<Self>,
        allow_blur_hide: bool,
    ) -> Self {
        let hwnd = PlatformWindow::extract_hwnd(window);
        let rounded_corners = hwnd
            .is_some_and(|h| PlatformWindow::set_window_corner_style(h, WindowCornerStyle::Round));
        let input_state =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索文件、应用或输入拼音…"));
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
            PlatformWindow::set_window_icon_from_exe(h);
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
            // Defer Win32 exact positioning and focus outside GPUI's App borrow so mixed-DPI
            // WM_DPICHANGED scaling cannot shrink or distort the initial Quick Search window.
            cx.spawn(async move |_, cx| {
                let should_place = weak
                    .read_with(cx, |this, _| this.visible && this.anim.is_none())
                    .unwrap_or(false);
                if !should_place {
                    return;
                }
                let _ = PlatformWindow::set_window_bounds_phys_exact(h, initial_target_phys, true);
                let fg_ok = PlatformWindow::force_foreground(h);
                tracing::debug!(
                    hwnd = format_args!("0x{h:x}"),
                    fg_ok,
                    ?initial_target_phys,
                    "SearchWindow deferred positioning and force_foreground"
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

        let input_sub = cx.subscribe_in(&input_state, window, |this, entity, ev, _, cx| match ev {
            InputEvent::Change => {
                if this.suppress_input_change_search {
                    this.query_text = entity.read(cx).value().to_string();
                    return;
                }
                this.query_text = entity.read(cx).value().to_string();
                this.rename_target = None;
                this.status_message = None;
                this.selected_idx = 0;
                this.result_scroll.scroll_to_item(0, ScrollStrategy::Top);
                this.schedule_search(true, cx);
                cx.notify();
            }
            InputEvent::PressEnter { .. } if this.rename_target.is_none() => {
                this.activate_selected(cx);
            }
            _ => {}
        });

        let rename_sub = cx.subscribe_in(&rename_input_state, window, |this, _, ev, window, cx| {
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
            } else if this.visible
                && this.allow_blur_hide
                && !is_hiding_windows_for_desktop_capture(cx)
            {
                if this.shown_at.elapsed() < BLUR_GRACE_PERIOD {
                    return;
                }
                this.hide("blur", cx);
                cx.notify();
            }
        });

        let services = controller.services();
        let index_stats = services.index_engine.stats();
        let source_revision = services.index_engine.search_revision();
        let preview_active = read_preview_active(services);
        let hotkey_hint = read_search_hotkey_hint(services);
        let initial_status = (!controller.os_hotkey_errors().is_empty())
            .then(|| HOTKEY_OCCUPIED_STATUS_MSG.to_owned());
        let result_row_height = compute_result_row_height(f32::from(cx.theme().font_size));

        let mut view = Self {
            controller,
            hwnd,
            rounded_corners,
            mode: initial_mode,
            input_state,
            rename_input_state,
            rename_target: None,
            query_text: String::new(),
            selected_category: FileCategory::All,
            results: Vec::new(),
            results_query: String::new(),
            results_category: FileCategory::All,
            result_row_height,
            result_item_sizes: Rc::new(Vec::new()),
            category_counts: CategoryCounts::default(),
            index_stats,
            source_revision,
            selected_idx: 0,
            hovered_idx: None,
            result_scroll: VirtualListScrollHandle::new(),
            show_sidebar: true,
            show_preview: true,
            preview_active,
            hotkey_hint,
            active_custom_preview_id: None,
            preview_content: None,
            cached_preview_image: None,
            app_icon_cache: HashMap::new(),
            app_icon_order: VecDeque::new(),
            app_icon_inflight: HashSet::new(),
            text_stream: None,
            preview_error: None,
            query_gen: ResultGeneration::default(),
            show_loading_indicator: false,
            results_anim_gen: 0,
            last_results_publish: None,
            active_context_menu: None,
            context_menu_gen: 0,
            show_anim_gen: 0,
            mode_anim_gen: 0,
            browse: FullSearchSession::default(),
            latest_query_gen: Arc::new(AtomicU64::new(0)),
            preview_gen: 0,
            latest_preview_gen: Arc::new(AtomicU64::new(0)),
            status_message: initial_status,
            anim: None,
            anim_gen: 0,
            allow_blur_hide,
            visible: true,
            shown_at,
            scan_poll_scheduled: false,
            window_handle: window.window_handle(),
            hidden_at: None,
            suppress_input_change_search: false,
            _subscriptions: vec![input_sub, rename_sub, activation_sub],
        };
        cx.on_release(|this, cx| {
            this.controller
                .clear_search_window_handle(this.window_handle);
            this.invalidate_preview(cx);
            for source in this.app_icon_cache.values().flatten() {
                release_image(source, cx);
            }
        })
        .detach();
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |this, cx| this.hide("close", cx)).is_err()
        });
        if view.index_stats.is_scanning {
            view.ensure_scan_poll(cx);
        }
        view.schedule_search(false, cx);
        view
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn show(
        &mut self,
        force_mode: Option<SearchMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hidden_elapsed = self.hidden_at.take().map(|t| t.elapsed());
        let configured_secs = self
            .controller
            .services()
            .settings
            .read()
            .search_auto_clear_secs;
        if should_auto_clear_query(
            hidden_elapsed,
            configured_secs,
            self.has_clearable_search_state(),
        ) || (self.query_text.is_empty() && !self.input_state.read(cx).value().is_empty())
        {
            self.clear_search_state(window, cx);
        }
        let t0 = Instant::now();
        self.visible = true;
        self.controller.set_search_window_visible(true);
        self.shown_at = t0;
        self.index_stats = self.controller.services().index_engine.stats();
        if self.index_stats.is_scanning {
            self.ensure_scan_poll(cx);
        }
        self.anim = None;
        self.anim_gen = self.anim_gen.wrapping_add(1);
        self.show_anim_gen = self.show_anim_gen.wrapping_add(1);
        if let Some(mode) = force_mode {
            self.mode = mode;
        }
        self.status_message = (!self.controller.os_hotkey_errors().is_empty())
            .then(|| HOTKEY_OCCUPIED_STATUS_MSG.to_owned());
        self.preview_active = read_preview_active(self.controller.services());
        self.hotkey_hint = read_search_hotkey_hint(self.controller.services());
        self.input_state
            .update(cx, |state, cx| state.focus(window, cx));
        let input_for_frame = self.input_state.clone();
        window.on_next_frame(move |window, cx| {
            input_for_frame.update(cx, |state, cx| state.focus(window, cx));
        });
        if let Some(h) = self.hwnd {
            let (work, dpi) = PlatformWindow::monitor_work_area_and_dpi_for_cursor();
            let (quick, full) = compute_search_rects(work, dpi);
            let target_phys = match self.mode {
                SearchMode::Quick => quick,
                SearchMode::Full => full,
            };
            let win_handle = window.window_handle();
            let weak = cx.entity().downgrade();
            // Defer Win32 move/resize + ShowWindow/SetForegroundWindow outside GPUI's App borrow
            // so warm re-show follows the mouse's current monitor with exact physical dimensions.
            cx.spawn(async move |_, cx| {
                let should_show = weak
                    .read_with(cx, |this, _| this.visible && this.anim.is_none())
                    .unwrap_or(false);
                if !should_show {
                    return;
                }
                let _ = PlatformWindow::set_window_bounds_phys_exact(h, target_phys, true);
                let fg_ok = PlatformWindow::force_foreground(h);
                tracing::debug!(
                    hwnd = format_args!("0x{h:x}"),
                    fg_ok,
                    ?target_phys,
                    "SearchWindow warm show deferred positioning and force_foreground"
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
        self.controller.set_search_window_visible(false);
        self.hidden_at = Some(Instant::now());
        self.browse = FullSearchSession::default();
        self.controller.services().index_engine.next_query_gen();
        self.invalidate_preview(cx);
        self.query_gen.published = None;
        self.show_loading_indicator = false;
        self.active_context_menu = None;
        self.latest_query_gen.fetch_add(1, Ordering::Relaxed);
        self.trim_app_icon_cache(APP_ICON_CACHE_HIDDEN_LIMIT, cx);
        self.results.clear();
        self.results.shrink_to_fit();
        self.selected_idx = 0;
        self.hovered_idx = None;
        self.result_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.result_item_sizes = Rc::new(Vec::new());
        self.app_icon_inflight.shrink_to_fit();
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
        self.reschedule_hidden_auto_clear(cx);
    }

    fn has_clearable_search_state(&self) -> bool {
        !self.query_text.is_empty() || self.selected_category != FileCategory::All
    }

    fn clear_search_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query_text.clear();
        self.selected_category = FileCategory::All;
        self.selected_idx = 0;
        self.hovered_idx = None;
        self.rename_target = None;
        self.active_context_menu = None;
        self.show_loading_indicator = false;
        self.browse = FullSearchSession::default();
        self.results.clear();
        self.results_query.clear();
        self.results_category = FileCategory::All;
        self.result_item_sizes = Rc::new(Vec::new());
        self.result_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.suppress_input_change_search = true;
        self.input_state
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.suppress_input_change_search = false;
    }

    pub fn reschedule_hidden_auto_clear(&mut self, cx: &mut Context<Self>) {
        self.controller.reschedule_idle_memory_release(cx);
    }

    /// Destroys this hidden search window so background memory (GPU/swap caches) can be reclaimed.
    pub(crate) fn destroy_for_idle_release(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.visible {
            return false;
        }
        self.trim_app_icon_cache(0, cx);
        self.invalidate_preview(cx);
        self.controller
            .clear_search_window_handle(window.window_handle());
        self.controller.set_search_window_visible(false);
        window.remove_window();
        true
    }

    fn invalidate_preview(&mut self, cx: &mut App) {
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self.latest_preview_gen
            .store(self.preview_gen, Ordering::Relaxed);
        if let Some(source) = self.cached_preview_image.take() {
            release_image(&source, cx);
        }
        self.active_custom_preview_id = None;
        self.preview_content = None;
        self.text_stream = None;
        self.preview_error = None;
    }

    pub fn refresh_search(&mut self, cx: &mut Context<Self>) {
        self.schedule_search(false, cx);
        cx.notify();
    }

    pub fn refresh_hotkeys(&mut self, cx: &mut Context<Self>) {
        self.hotkey_hint = read_search_hotkey_hint(self.controller.services());
        cx.notify();
    }

    /// Updates the status bar message shown at the bottom of the search window.
    pub fn set_status_message(&mut self, message: String, cx: &mut Context<Self>) {
        self.status_message = Some(message);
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

    /// Updates cached index stats and refreshes the results when the active view needs it.
    pub fn refresh_index_status(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.update_index_status(cx);
    }

    fn quick_empty(&self) -> bool {
        self.mode == SearchMode::Quick && self.query_text.trim().is_empty()
    }

    fn update_index_status(&mut self, cx: &mut Context<Self>) {
        let engine = &self.controller.services().index_engine;
        let previous = std::mem::replace(&mut self.index_stats, engine.stats());
        if self.visible {
            let current = engine.search_revision();
            if self.index_stats.is_scanning {
                self.ensure_scan_poll(cx);
            }
            let structural_change = source_changed(self.source_revision, current)
                || previous.mode != self.index_stats.mode
                || previous.offline_roots != self.index_stats.offline_roots
                || (previous.is_scanning && !self.index_stats.is_scanning);
            let data_changed = previous.file_count != self.index_stats.file_count
                || previous.dir_count != self.index_stats.dir_count
                || previous.last_updated_ts != self.index_stats.last_updated_ts
                || self.source_revision.files != current.files;
            let awaiting_first_results = self.results.is_empty()
                && (self.browse.failed
                    || (previous.file_count == 0 && self.index_stats.file_count > 0)
                    || (self.quick_empty() && self.query_gen.published.is_none()));
            if should_auto_research_on_index_status(
                structural_change,
                data_changed,
                awaiting_first_results,
            ) {
                self.schedule_search(false, cx);
            }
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
        self.mode = target;
        self.mode_anim_gen = self.mode_anim_gen.wrapping_add(1);
        if cx.reduce_motion() {
            // Reduced motion: jump straight to the target bounds with zero interpolation frames.
            // Dispatch SetWindowPos outside GPUI's borrow (same as animated steps) to avoid
            // synchronous WM_MOVE/WM_SIZE re-entrancy.
            self.anim = None;
            self.anim_gen = self.anim_gen.wrapping_add(1);
            if self.rename_target.is_none() {
                self.input_state
                    .update(cx, |state, cx| state.focus(window, cx));
            }
            let win_handle = window.window_handle();
            let weak = cx.entity().downgrade();
            cx.spawn(async move |_, cx| {
                let should_apply = weak
                    .read_with(cx, |this, _| {
                        this.visible && this.anim.is_none() && this.mode == target
                    })
                    .unwrap_or(false);
                if !should_apply {
                    return;
                }
                let _ = PlatformWindow::set_window_bounds_phys_exact(h, to, true);
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        if this.visible
                            && this.anim.is_none()
                            && this.mode == target
                            && this.rename_target.is_none()
                        {
                            this.input_state
                                .update(cx, |state, cx| state.focus(window, cx));
                        }
                    });
                });
            })
            .detach();
            self.schedule_search(false, cx);
            cx.notify();
            return;
        }
        let now = Instant::now();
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
        tracing::info!(
            ?target,
            dpi,
            ?from,
            ?to,
            "SearchWindow bounds animation start"
        );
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
                if step.done {
                    let _ = PlatformWindow::set_window_bounds_phys_exact(
                        step.hwnd,
                        step.rect,
                        step.ensure_topmost,
                    );
                    let actual = PlatformWindow::get_window_rect_phys(step.hwnd);
                    tracing::info!(
                        target = ?step.target_mode,
                        total_ms = format_args!("{:.1}", step.total_ms),
                        frames = step.frames,
                        max_gap_ms = format_args!("{:.1}", step.max_gap_ms),
                        final_rect = ?actual,
                        "SearchWindow bounds animation done"
                    );
                } else {
                    PlatformWindow::set_window_bounds_phys(
                        step.hwnd,
                        step.rect,
                        step.ensure_topmost,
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

    fn schedule_loading_indicator_timer(&self, generation: u64, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(MOTION_FAST).await;
            let _ = weak.update(cx, |this, cx| {
                if this.visible
                    && this.query_gen.requested == generation
                    && this.query_gen.published.is_none()
                {
                    this.show_loading_indicator = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn note_results_publish_for_motion(&mut self, next_query: &str, next_category: FileCategory) {
        let was_empty = self.results.is_empty();
        let context_changed =
            self.results_query != next_query || self.results_category != next_category;
        let elapsed_since_last = self.last_results_publish.map(|t| t.elapsed());
        if should_animate_results_transition(was_empty, context_changed, elapsed_since_last) {
            self.results_anim_gen = self.results_anim_gen.wrapping_add(1);
        }
        self.last_results_publish = Some(Instant::now());
    }

    fn schedule_search(&mut self, debounce: bool, cx: &mut Context<Self>) {
        if self.mode == SearchMode::Full {
            self.schedule_full_page(true, debounce, cx);
            return;
        }
        self.browse = FullSearchSession::default();
        let services = self.controller.services().clone();
        self.source_revision = services.index_engine.search_revision();
        let my_gen = services.index_engine.next_query_gen();
        self.query_gen.request(my_gen);
        self.show_loading_indicator = false;
        self.latest_query_gen.store(my_gen, Ordering::Relaxed);
        self.invalidate_preview(cx);
        if !self.visible {
            return;
        }
        self.schedule_loading_indicator_timer(my_gen, cx);
        self.hovered_idx = None;

        let query = self.query_text.clone();
        let category = effective_category(self.mode, self.selected_category);
        let result_query = query.trim().to_owned();
        let limit = QUICK_RESULT_LIMIT;
        let providers = services.ext_manager.read().search_providers();
        self.preview_active = read_preview_active(&services);

        let weak = cx.entity().downgrade();
        let index_engine = services.index_engine.clone();
        let storage = services.storage.clone();
        let mru_cache = services.mru_cache.clone();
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
                let context =
                    Arc::new(ranking_context(storage.as_ref(), &index_engine, &mru_cache));
                let trimmed = query.trim();
                let query_providers = !trimmed.is_empty() && !providers.is_empty();
                let index_result = if trimmed.is_empty() {
                    index_engine
                        .search_ranked_page(
                            &RankedPageRequest {
                                category,
                                query: String::new(),
                                page_size: limit as u16,
                                context,
                                session_id: my_gen,
                                cursor: None,
                            },
                            my_gen,
                        )
                        .ok()
                        .map(|page| (page.items, page.counts))
                } else {
                    index_engine.search_ranked(
                        &RankedQuery {
                            query: query.clone(),
                            category,
                            limit,
                            context,
                        },
                        my_gen,
                    )
                };
                let (index_items, counts) = match index_result {
                    Some(result) => result,
                    None => {
                        if latest_query_gen.load(Ordering::Relaxed) != my_gen || !query_providers {
                            return None;
                        }
                        (Vec::new(), CategoryCounts::default())
                    }
                };

                let index_rows = indexed_rows(trimmed, index_items);
                let merged = if query_providers {
                    let sq = SearchQuery {
                        text: trimmed.to_owned(),
                        category,
                        limit: 10,
                    };
                    let mut provider_items = Vec::new();
                    for provider in providers {
                        if latest_query_gen.load(Ordering::Relaxed) != my_gen {
                            return None;
                        }
                        for mut item in provider.query(&sq) {
                            if item.id.starts_with("shell-app:") {
                                item.id = format!("provider:{}:{}", provider.id(), item.id);
                            }
                            provider_items.push(item);
                        }
                    }
                    let groups = collect_provider_groups(trimmed, provider_items);
                    let ranked = merge_ranked_by_score(groups.ranked, index_rows);
                    assemble_quick_results(groups.top, ranked, groups.bottom, limit)
                } else {
                    let mut rows = index_rows;
                    rows.truncate(limit);
                    rows
                };
                Some((merged, counts))
            });

            let Some((items, counts)) = bg_task.await else {
                let _ = weak.update(cx, |this, cx| {
                    if this.query_gen.requested == my_gen && this.query_gen.published.is_none() {
                        this.show_loading_indicator = false;
                        cx.notify();
                    }
                });
                return;
            };

            let _ = weak.update(cx, |this, cx| {
                if !this.visible || !this.query_gen.publish(my_gen) {
                    return;
                }
                this.show_loading_indicator = false;
                this.note_results_publish_for_motion(&result_query, category);
                this.result_item_sizes =
                    Rc::new(vec![size(px(0.0), px(this.result_row_height)); items.len()]);
                let published_context = (!this.results.is_empty())
                    .then_some((this.results_query.as_str(), this.results_category));
                let previous = this
                    .results
                    .get(this.selected_idx)
                    .map(|row| result_key(&row.item));
                match resolve_selected_row_index(
                    &items,
                    previous.as_deref(),
                    this.selected_idx,
                    published_context,
                    &result_query,
                    category,
                ) {
                    Some(index) => this.selected_idx = index,
                    None => {
                        this.selected_idx = 0;
                        this.result_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    }
                }
                this.results = items;
                this.results_query = result_query;
                this.results_category = category;
                this.category_counts = counts;
                if this.selected_idx >= this.results.len() {
                    this.selected_idx = this.results.len().saturating_sub(1);
                }
                if this.mode == SearchMode::Full && this.show_preview {
                    this.schedule_preview(false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn schedule_full_page(&mut self, reset: bool, debounce: bool, cx: &mut Context<Self>) {
        if !self.visible || self.mode != SearchMode::Full {
            return;
        }
        let cursor = if reset {
            None
        } else {
            self.browse.cursor().cloned()
        };
        if !reset && (cursor.is_none() || self.browse.loading()) {
            return;
        }
        let services = self.controller.services().clone();
        let engine = services.index_engine.clone();
        let requested_revision = engine.search_revision();
        self.source_revision = requested_revision;
        let generation = engine.next_query_gen();
        if !self.browse.begin(generation, reset) {
            return;
        }
        if reset {
            self.query_gen.request(generation);
            self.show_loading_indicator = false;
            self.latest_query_gen.store(generation, Ordering::Relaxed);
            self.invalidate_preview(cx);
            self.hovered_idx = None;
            self.preview_active = read_preview_active(&services);
            self.schedule_loading_indicator_timer(generation, cx);
        }
        let session_id = self.browse.session_id;
        let category = effective_category(self.mode, self.selected_category);
        let query = self.query_text.trim().to_owned();
        let result_query = query.clone();
        let context = self.browse.context.clone();
        let storage = services.storage.clone();
        let mru_cache = services.mru_cache.clone();
        let latest = self.latest_query_gen.clone();
        let providers = if !query.is_empty() {
            services.ext_manager.read().search_providers()
        } else {
            Vec::new()
        };
        cx.spawn(async move |weak, cx| {
            if debounce {
                cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            }
            if latest.load(Ordering::Relaxed) != session_id {
                return;
            }
            let (result, context) = cx
                .background_executor()
                .spawn(async move {
                    let context = context.unwrap_or_else(|| {
                        Arc::new(ranking_context(storage.as_ref(), &engine, &mru_cache))
                    });
                    let result = engine
                        .search_ranked_page(
                            &RankedPageRequest {
                                category,
                                query: query.clone(),
                                session_id,
                                page_size: 100,
                                context: context.clone(),
                                cursor,
                            },
                            generation,
                        )
                        .map(|page| (page.items, page.counts, page.next_cursor));
                    let result = match result {
                        Err(BrowseError::Unavailable(_))
                            if reset
                                && latest.load(Ordering::Relaxed) == session_id
                                && !query.is_empty()
                                && !providers.is_empty() =>
                        {
                            Ok((Vec::new(), CategoryCounts::default(), None))
                        }
                        result => result,
                    };
                    let result = result.map(|(items, counts, cursor)| {
                        let index_rows = indexed_rows(&query, items);
                        let mut provider_items = Vec::new();
                        if !providers.is_empty() {
                            let args = SearchQuery {
                                text: query.clone(),
                                category,
                                limit: 10,
                            };
                            for provider in providers {
                                for mut item in provider.query(&args) {
                                    if item.id.starts_with("shell-app:") {
                                        item.id = format!("provider:{}:{}", provider.id(), item.id);
                                    }
                                    provider_items.push(item);
                                }
                            }
                        }
                        let groups = collect_provider_groups(&query, provider_items);
                        let body = if reset {
                            let mut body = groups.top;
                            body.extend(merge_ranked_by_score(groups.ranked, index_rows));
                            body
                        } else {
                            index_rows
                        };
                        (body, groups.bottom, counts, cursor)
                    });
                    (result, context)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if !this.visible
                    || this.mode != SearchMode::Full
                    || this.browse.session_id != session_id
                {
                    return;
                }
                let current = this.controller.services().index_engine.search_revision();
                if source_changed(requested_revision, current) {
                    this.schedule_full_page(true, false, cx);
                    cx.notify();
                    return;
                }
                match result {
                    Ok((body_items, bottom_items, counts, cursor)) => {
                        if !this.browse.accept(generation, cursor) {
                            return;
                        }
                        if reset {
                            this.show_loading_indicator = false;
                            this.note_results_publish_for_motion(&result_query, category);
                        }
                        this.browse.context = Some(context);
                        if reset {
                            let mut items = body_items;
                            items.extend(bottom_items);
                            let published_context = (!this.results.is_empty())
                                .then_some((this.results_query.as_str(), this.results_category));
                            let previous = this
                                .results
                                .get(this.selected_idx)
                                .map(|row| result_key(&row.item));
                            match resolve_selected_row_index(
                                &items,
                                previous.as_deref(),
                                this.selected_idx,
                                published_context,
                                &result_query,
                                category,
                            ) {
                                Some(index) => this.selected_idx = index,
                                None => {
                                    this.selected_idx = 0;
                                    this.result_scroll.scroll_to_item(0, ScrollStrategy::Top);
                                }
                            }
                            this.results = items;
                            this.results_query = result_query;
                            this.results_category = category;
                            this.category_counts = counts;
                            this.result_item_sizes =
                                Rc::new(vec![
                                    size(px(0.), px(this.result_row_height));
                                    this.results.len()
                                ]);
                            if this.query_gen.publish(generation) && this.show_preview {
                                this.schedule_preview(false, cx);
                            }
                        } else {
                            strip_trailing_bottom_rows(&mut this.results);
                            this.results.extend(body_items);
                            this.results.extend(bottom_items);
                            Rc::make_mut(&mut this.result_item_sizes).resize(
                                this.results.len(),
                                size(px(0.), px(this.result_row_height)),
                            );
                            if this.selected_idx >= this.results.len() {
                                this.selected_idx = this.results.len().saturating_sub(1);
                            }
                            if let Some(next) = this
                                .browse
                                .take_advance(this.selected_idx, this.results.len())
                            {
                                this.select_index(next, cx);
                            }
                        }
                        this.status_message = None;
                    }
                    Err(error) => {
                        if reset {
                            this.show_loading_indicator = false;
                        }
                        let cursor = this.browse.cursor().cloned();
                        if !this.browse.accept(generation, cursor) {
                            return;
                        }
                        if matches!(error, BrowseError::CursorInvalid) && !reset {
                            this.schedule_full_page(true, false, cx);
                        } else {
                            this.browse.failed = true;
                            this.status_message = Some("索引页暂未就绪".into());
                        }
                    }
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
                this.update_index_status(cx);
            });
        })
        .detach();
    }

    fn schedule_preview(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.invalidate_preview(cx);
        if !self.visible || self.query_gen.published.is_none() {
            return;
        }
        let my_gen = self.preview_gen;

        let ext_manager = self.controller.services().ext_manager.clone();
        let ui_contributions = self.controller.services().ui_contributions.clone();
        self.preview_active = read_preview_active(self.controller.services());

        let Some(entry) = self
            .results
            .get(self.selected_idx)
            .and_then(|row| row.item.file_entry.clone())
        else {
            return;
        };

        if !self.preview_active || self.mode != SearchMode::Full || !self.show_preview {
            return;
        }

        let latest_preview_gen = Arc::clone(&self.latest_preview_gen);
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            if debounce {
                cx.background_executor().timer(PREVIEW_DEBOUNCE).await;
            }
            if latest_preview_gen.load(Ordering::Relaxed) != my_gen {
                return;
            }
            let bg = cx.background_executor().spawn(async move {
                if latest_preview_gen.load(Ordering::Relaxed) != my_gen {
                    return None;
                }
                // Arbitrate between active custom UI views and static providers,
                // then release all locks before performing any disk I/O.
                let (custom_winner, static_provider) = {
                    let mgr = ext_manager.read();
                    if !mgr.has_capability(HostCapability::PreviewPanel) {
                        (None, None)
                    } else {
                        let ui_reg = ui_contributions.read();
                        let custom_matches =
                            ui_reg.matching_preview_views(&entry, |id| mgr.is_active(id));
                        let custom_infos: Vec<PreviewProviderInfo> = custom_matches
                            .into_iter()
                            .map(|(info, _)| PreviewProviderInfo {
                                id: info.id,
                                extension_id: info.extension_id,
                                extension_name: info.extension_name,
                                priority: info.priority,
                                supported_extensions: info.supported_extensions,
                            })
                            .collect();
                        match mgr.resolve_preview_winner(&entry, &custom_infos) {
                            Some(winner_id) if ui_reg.preview_view_by_id(&winner_id).is_some() => {
                                (Some(winner_id), None)
                            }
                            Some(_) => (None, mgr.preview_provider_for(&entry)),
                            None => (None, None),
                        }
                    }
                };

                if let Some(winner_id) = custom_winner {
                    return Some(Ok(PreviewLoadResult::Custom(winner_id)));
                }
                let Some(provider) = static_provider else {
                    return Some(Ok(PreviewLoadResult::None));
                };
                if latest_preview_gen.load(Ordering::Relaxed) != my_gen {
                    return None;
                }
                match provider.open_text_stream(&entry) {
                    Ok(Some(source)) => match source.read_chunk(0, STREAM_CHUNK_BYTES) {
                        Ok(first_chunk) => Some(Ok(PreviewLoadResult::Stream {
                            source,
                            first_chunk,
                        })),
                        Err(err) => Some(Err(err)),
                    },
                    Ok(None) => Some(provider.preview(&entry).map(PreviewLoadResult::Static)),
                    Err(err) => Some(Err(err)),
                }
            });
            let Some(result) = bg.await else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                if this.preview_gen != my_gen {
                    return;
                }
                match result {
                    Ok(PreviewLoadResult::Custom(id)) => this.active_custom_preview_id = Some(id),
                    Ok(PreviewLoadResult::Stream {
                        source,
                        first_chunk,
                    }) => {
                        this.text_stream = Some(TextStreamState::new(source, first_chunk));
                    }
                    Ok(PreviewLoadResult::Static(content)) => {
                        this.cached_preview_image = match &content {
                            PreviewContent::ImageThumbnail { png_bytes, .. } => {
                                Some(image_source_from_png_bytes(png_bytes))
                            }
                            PreviewContent::Image { path, .. }
                            | PreviewContent::ImagePath(path) => Some(PathBuf::from(path).into()),
                            _ => None,
                        };
                        if let Some(source) = &this.cached_preview_image {
                            claim_image(source, cx);
                        }
                        this.preview_content = Some(content);
                    }
                    Ok(PreviewLoadResult::None) => {}
                    Err(err) => this.preview_error = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_text_chunk(&mut self, restart: bool, cx: &mut Context<Self>) {
        let Some(stream) = self.text_stream.as_mut() else {
            return;
        };
        if stream.loading_next || (!restart && stream.is_eof()) {
            return;
        }
        let source = Arc::clone(&stream.source);
        let next_offset = if restart { 0 } else { stream.loaded_end() };
        let my_gen = self.preview_gen;
        let latest_preview_gen = Arc::clone(&self.latest_preview_gen);
        stream.loading_next = true;
        cx.notify();

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let bg = cx.background_executor().spawn(async move {
                if latest_preview_gen.load(Ordering::Relaxed) != my_gen {
                    return None;
                }
                Some(source.read_chunk(next_offset, STREAM_CHUNK_BYTES))
            });
            let Some(result) = bg.await else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                if this.preview_gen != my_gen {
                    return;
                }
                if let Some(stream) = this.text_stream.as_mut() {
                    stream.loading_next = false;
                    match result {
                        Ok(chunk) => {
                            if restart {
                                stream.chunks.clear();
                                stream.dropped_prefix = false;
                            }
                            stream.push_chunk(chunk);
                            this.preview_error = None;
                        }
                        Err(err) => {
                            this.preview_error = Some(err.to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_index(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.results.is_empty() || self.query_gen.published.is_none() {
            return;
        }
        let clamped = idx.min(self.results.len() - 1);
        if clamped != self.selected_idx {
            self.selected_idx = clamped;
            self.result_scroll
                .scroll_to_item(clamped, ScrollStrategy::Top);
            if self.mode == SearchMode::Full && self.show_preview {
                self.schedule_preview(true, cx);
            }
            cx.notify();
        }
    }

    fn activate_selected(&mut self, cx: &mut Context<Self>) {
        if !self.visible || self.query_gen.published.is_none() || self.rename_target.is_some() {
            return;
        }
        let Some(item) = self
            .results
            .get(self.selected_idx)
            .map(|row| row.item.clone())
        else {
            return;
        };
        if item.id.starts_with("shell-app:")
            && item.file_entry.is_none()
            && item.command_id.is_none()
        {
            let controller = self.controller.clone();
            let key = item.id;
            let weak = cx.weak_entity();
            let generation = self.query_gen.requested;
            cx.defer(move |cx| {
                if matches!(
                    weak.read_with(cx, |this, _| this.query_gen.accepts(generation)),
                    Ok(true)
                ) && let Err(err) = controller.launch_search_app(&key, cx)
                {
                    let _ =
                        weak.update(cx, |this, cx| this.set_status_message(err.to_string(), cx));
                }
            });
            return;
        }
        if let Some(cmd_id) = item.command_id {
            // Core commands may toggle this same window. Leave its update first,
            // then check that the originating query still owns the action.
            let controller = self.controller.clone();
            let generation = self.query_gen.requested;
            let weak = cx.weak_entity();
            cx.defer(move |cx| {
                let current = weak.read_with(cx, |this, _| this.query_gen.accepts(generation));
                if !matches!(current, Ok(true)) {
                    return;
                }
                if let Err(err) = controller.execute_command(&cmd_id, item.payload.as_deref(), cx) {
                    let _ =
                        weak.update(cx, |this, cx| this.set_status_message(err.to_string(), cx));
                }
            });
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

    fn open_context_menu(
        &mut self,
        entry: FileEntry,
        generation: u64,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.query_gen.accepts(generation) || self.rename_target.is_some() {
            return;
        }
        let services = self.controller.services().clone();
        let weak = cx.weak_entity();
        self.present_context_menu(position, window, cx, move |menu, window, cx| {
            let (core_actions, pinned_actions, plugin_actions) = services
                .ext_manager
                .read()
                .resolved_context_actions_for(&entry);
            let mut menu = menu.min_w(px(220.0));
            for act in core_actions {
                let cmd = act.command_id;
                let is_delete = cmd == CMD_FILE_DELETE;
                let entry_c = entry.clone();
                let weak_c = weak.clone();
                let mut popup_item =
                    PopupMenuItem::new(act.label).on_click(move |_, window, cx| {
                        let _ = weak_c.update(cx, |this, cx| {
                            this.run_context_action(generation, &cmd, &entry_c, window, cx);
                        });
                    });
                if is_delete {
                    popup_item = popup_item.danger();
                }
                menu = menu.item(popup_item);
            }
            let has_pinned = !pinned_actions.is_empty();
            let plugin_groups = group_actions_by_extension(plugin_actions);
            let has_groups = !plugin_groups.is_empty();
            if has_pinned || has_groups {
                menu = menu.separator();
            }
            for resolved in pinned_actions {
                let cmd = resolved.action.command_id;
                let entry_c = entry.clone();
                let weak_c = weak.clone();
                let label = resolved.action.label;
                let ext_name = resolved.extension_name;
                let a11y_label = format!("{label}（{ext_name}）");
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
                            .child(div().text_xs().text_color(muted).child(ext_name.clone()))
                    })
                    .accessibility_label(a11y_label)
                    .on_click(move |_, window, cx| {
                        let _ = weak_c.update(cx, |this, cx| {
                            this.run_context_action(generation, &cmd, &entry_c, window, cx);
                        });
                    }),
                );
            }
            if has_pinned && has_groups {
                menu = menu.separator();
            }
            for (ext_name, actions) in plugin_groups {
                let entry_for_sub = entry.clone();
                let weak_for_sub = weak.clone();
                menu = menu.submenu(ext_name, window, cx, move |mut sub, _, _| {
                    sub = sub.min_w(px(180.0));
                    for resolved in &actions {
                        let cmd = resolved.action.command_id.clone();
                        let entry_c = entry_for_sub.clone();
                        let weak_c = weak_for_sub.clone();
                        sub = sub.item(PopupMenuItem::new(resolved.action.label.clone()).on_click(
                            move |_, window, cx| {
                                let _ = weak_c.update(cx, |this, cx| {
                                    this.run_context_action(generation, &cmd, &entry_c, window, cx);
                                });
                            },
                        ));
                    }
                    sub
                });
            }
            menu
        });
    }

    fn present_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: impl FnOnce(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu,
    ) {
        // Drop any previous hosted menu (and its dismiss subscription) before building a new one.
        self.active_context_menu = None;
        self.context_menu_gen = self.context_menu_gen.wrapping_add(1);
        let menu_gen = self.context_menu_gen;
        let menu = PopupMenu::build(window, cx, build);
        if menu.read(cx).is_empty() {
            return;
        }

        let menu_focus_handle = menu.focus_handle(cx);
        let dismiss_sub = cx.subscribe_in(
            &menu,
            window,
            move |this, _, _: &DismissEvent, window, cx| {
                // Ignore a stale dismiss arriving after a newer menu has replaced this one.
                if this
                    .active_context_menu
                    .as_ref()
                    .is_some_and(|m| m.generation == menu_gen)
                {
                    this.active_context_menu = None;
                    if this.visible && this.rename_target.is_none() {
                        this.input_state
                            .update(cx, |state, cx| state.focus(window, cx));
                    }
                    cx.notify();
                }
            },
        );

        self.active_context_menu = Some(ActiveContextMenu {
            generation: menu_gen,
            position,
            menu: menu.clone(),
            _dismiss_sub: dismiss_sub,
        });
        menu_focus_handle.focus(window, cx);
        cx.notify();
    }

    fn open_shell_app_context_menu(
        &mut self,
        key: String,
        generation: u64,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.query_gen.accepts(generation) || self.rename_target.is_some() {
            return;
        }
        let info = self.controller.shell_app_menu_info(&key);
        let can_run_admin = info
            .as_ref()
            .and_then(|i| i.target_path.as_deref())
            .is_some_and(|path| {
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            });
        let can_reveal = info.as_ref().is_some_and(|i| {
            i.target_path.is_some() || i.install_dir.as_ref().is_some_and(|dir| dir.is_dir())
        });
        let can_copy_path = info
            .as_ref()
            .and_then(|i| i.target_path.as_ref())
            .is_some_and(|path| !path.as_os_str().is_empty());

        let weak = cx.weak_entity();
        self.present_context_menu(position, window, cx, move |menu, _, _| {
            let mut menu = menu.min_w(px(220.0));
            for (action, label, enabled) in [
                (SHELL_APP_ACTION_OPEN, "打开", true),
                (
                    SHELL_APP_ACTION_RUN_AS_ADMIN,
                    "以管理员身份运行",
                    can_run_admin,
                ),
                (SHELL_APP_ACTION_REVEAL, "打开所在位置", can_reveal),
                (SHELL_APP_ACTION_COPY_PATH, "复制路径", can_copy_path),
                (SHELL_APP_ACTION_COPY_AUMID, "复制应用 ID", true),
            ] {
                if !enabled {
                    continue;
                }
                let key_c = key.clone();
                let weak_c = weak.clone();
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                    let _ = weak_c.update(cx, |this, cx| {
                        this.run_shell_context_action(action, &key_c, cx);
                    });
                }));
            }
            menu
        });
    }

    fn run_shell_context_action(&mut self, action: &str, key: &str, cx: &mut Context<Self>) {
        self.active_context_menu = None;
        match self.controller.execute_shell_app_action(action, key, cx) {
            Ok(()) => {
                if action == SHELL_APP_ACTION_COPY_PATH {
                    self.status_message = Some("路径已复制到剪贴板".to_owned());
                } else if action == SHELL_APP_ACTION_COPY_AUMID {
                    self.status_message = Some("应用 ID 已复制到剪贴板".to_owned());
                }
            }
            Err(err) => {
                self.status_message = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn open_command_context_menu(
        &mut self,
        secondary_actions: Vec<nianova_ext_sdk::SearchResultAction>,
        command: Option<(String, Option<String>)>,
        generation: u64,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.query_gen.accepts(generation) || self.rename_target.is_some() {
            return;
        }
        let fallback = if secondary_actions.is_empty() {
            command
        } else {
            None
        };
        let weak = cx.weak_entity();
        self.present_context_menu(position, window, cx, move |menu, _, _| {
            let mut menu = menu.min_w(px(200.0));
            for action in secondary_actions {
                let cmd = action.command_id;
                let payload = action.payload;
                let weak_c = weak.clone();
                let mut item = PopupMenuItem::new(action.label).on_click(move |_, _, cx| {
                    let _ = weak_c.update(cx, |this, cx| {
                        this.run_secondary_command(generation, &cmd, payload.as_deref(), cx);
                    });
                });
                if action.is_danger {
                    item = item.danger();
                }
                menu = menu.item(item);
            }
            if let Some((cmd, payload)) = fallback {
                menu = menu.item(PopupMenuItem::new("执行 / 打开").on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.run_secondary_command(generation, &cmd, payload.as_deref(), cx);
                    });
                }));
            }
            menu
        });
    }

    fn run_secondary_command(
        &mut self,
        generation: u64,
        command_id: &str,
        payload: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if !self.query_gen.accepts(generation) || self.rename_target.is_some() {
            return;
        }
        self.active_context_menu = None;
        let controller = self.controller.clone();
        let command_id = command_id.to_owned();
        let payload = payload.map(str::to_owned);
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let current = weak.read_with(cx, |this, _| this.query_gen.accepts(generation));
            if !matches!(current, Ok(true)) {
                return;
            }
            if let Err(err) = controller.execute_command(&command_id, payload.as_deref(), cx) {
                let _ = weak.update(cx, |this, cx| this.set_status_message(err.to_string(), cx));
            }
        });
        cx.notify();
    }

    fn close_context_menu(
        &mut self,
        window: &mut Window,
        restore_focus: bool,
        cx: &mut Context<Self>,
    ) {
        if self.active_context_menu.take().is_some() {
            if restore_focus && self.visible && self.rename_target.is_none() {
                self.input_state
                    .update(cx, |state, cx| state.focus(window, cx));
            }
            cx.notify();
        }
    }

    fn run_context_action(
        &mut self,
        generation: u64,
        action_id: &str,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.query_gen.accepts(generation) || self.rename_target.is_some() {
            return;
        }
        tracing::debug!(action_id, path = %entry.path, "executing context menu action");
        if action_id == CMD_FILE_RENAME {
            let current_name = entry.name.clone();
            self.active_context_menu = None;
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
                if action_id == nianova_core::CMD_FILE_COPY_PATH {
                    self.status_message = Some("路径已复制到剪贴板".to_owned());
                } else if action_id == CMD_FILE_DELETE {
                    self.status_message = Some(format!("正在移至回收站：{}", entry.name));
                }
            }
            Err(err) => {
                tracing::warn!(
                    action_id,
                    path = %entry.path,
                    error = %err,
                    "context menu action failed"
                );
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
        let new_name = new_name.trim().to_owned();
        let task = self.controller.rename_file(entry, new_name.clone(), cx);
        self.status_message = Some("正在重命名…".to_owned());
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.status_message = Some(match result {
                    Ok(_) => {
                        this.refresh_search(cx);
                        format!("已重命名为：{new_name}")
                    }
                    Err(err) => err.to_string(),
                });
                cx.notify();
            });
        })
        .detach();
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            .query_gen
            .published
            .and_then(|_| self.results.get(self.selected_idx))
            .and_then(|row| row.item.file_entry.clone());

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
        } else if self.show_loading_indicator {
            "搜索中…".to_owned()
        } else if is_full {
            status_summary
        } else {
            format!("↑↓ 选择 · Enter 打开 · 右键 菜单 · {hotkey_hint} 展开 · Esc 隐藏")
        };

        let status_dot = if self.index_stats.is_scanning {
            Some(
                div()
                    .id("search-status-scan-dot")
                    .w(px(6.0))
                    .h(px(6.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(accent)
                    .with_animation(
                        "search-status-scan-pulse",
                        Animation::new(MOTION_PULSE)
                            .repeat()
                            .with_easing(pulsating_between(0.35, 1.0)),
                        |el, delta| el.opacity(delta),
                    ),
            )
        } else {
            None
        };

        let view_entity = cx.entity().clone();
        let item_sizes = self.result_item_sizes.clone();
        let pending = self.query_gen.published.is_none();
        let is_results_empty = self.results.is_empty();
        let show_loading_indicator = self.show_loading_indicator;
        let results_anim_gen = self.results_anim_gen;
        let show_anim_gen = self.show_anim_gen;
        let mode_anim_gen = self.mode_anim_gen;
        let active_menu = self
            .active_context_menu
            .as_ref()
            .map(|m| (m.generation, m.position, m.menu.clone()));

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
            .when(self.rounded_corners, |el| {
                el.rounded(px(design_tokens(cx).window_radius))
            })
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        if this.active_context_menu.is_some() {
                            this.close_context_menu(window, true, cx);
                            cx.stop_propagation();
                        } else if this.rename_target.is_some() {
                            this.cancel_rename(window, cx);
                        } else if this.mode == SearchMode::Full {
                            this.animate_to_mode(SearchMode::Quick, window, cx);
                        } else {
                            this.hide("escape", cx);
                            cx.notify();
                        }
                    }
                    "up" if this.rename_target.is_none() && this.active_context_menu.is_none() => {
                        if this.selected_idx > 0 {
                            this.select_index(this.selected_idx - 1, cx);
                        }
                    }
                    "down"
                        if this.rename_target.is_none()
                            && this.active_context_menu.is_none()
                            && this.selected_idx + 1 < this.results.len() =>
                    {
                        this.select_index(this.selected_idx + 1, cx);
                    }
                    "down"
                        if this.rename_target.is_none()
                            && this.active_context_menu.is_none()
                            && this.browse.cursor().is_some() =>
                    {
                        this.browse.advance_from(this.selected_idx);
                        this.schedule_full_page(false, false, cx);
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
                            .child(kbd(hotkey_hint)),
                    )
                    .when(is_full, |el| {
                        el.child(
                            ghost_button(
                                "toggle-sidebar-btn",
                                if self.show_sidebar {
                                    "隐藏分类"
                                } else {
                                    "显示分类"
                                },
                                cx,
                            )
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_sidebar = !this.show_sidebar;
                                cx.notify();
                            })),
                        )
                        .when(self.preview_active, |el| {
                            el.child(
                                ghost_button(
                                    "toggle-preview-btn",
                                    if self.show_preview {
                                        "隐藏预览"
                                    } else {
                                        "显示预览"
                                    },
                                    cx,
                                )
                                .small()
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.show_preview = !this.show_preview;
                                        this.schedule_preview(false, cx);
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                    })
                    .child(
                        primary_button(
                            "toggle-mode-btn",
                            if is_full { "收起" } else { "完整搜索" },
                            cx,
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
                            primary_button("rename-confirm-btn", "确认重命名", cx)
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_rename(window, cx);
                                })),
                        )
                        .child(
                            ghost_button("rename-cancel-btn", "取消", cx)
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_rename(window, cx);
                                })),
                        )
                        .with_animation(
                            "search-rename-bar-enter",
                            Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                            |el, delta| el.opacity(delta),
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
                                .overflow_y_scrollbar()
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
                                .children(FileCategory::all_filters().iter().copied().map(|cat| {
                                    let active = self.selected_category == cat;
                                    let count = self.category_counts.get(cat);
                                    let row_bg = if active { accent.opacity(0.14) } else { bg };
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
                                            this.rename_target = None;
                                            this.result_scroll
                                                .scroll_to_item(0, ScrollStrategy::Top);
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
                                }))
                                .with_animation(
                                    ("search-sidebar-enter", mode_anim_gen),
                                    Animation::new(MOTION_NORMAL).with_easing(ease_out_quint()),
                                    |el, delta| el.opacity(delta),
                                ),
                        )
                    })
                    // Center results column
                    .child(
                        div().flex_1().min_w_0().min_h_0().flex().flex_col().child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .pt_1p5()
                                .flex()
                                .flex_col()
                                .when(!pending && is_results_empty && is_empty_query, |el| {
                                    if is_full {
                                        el.child(empty_state(
                                            "没有可浏览的文件",
                                            "在索引设置中查看目录和扫描状态",
                                        ))
                                    } else {
                                        el.child(empty_state(
                                            "开始搜索",
                                            "输入关键词或拼音搜索文件与应用",
                                        ))
                                    }
                                })
                                .when(!pending && is_results_empty && !is_empty_query, |el| {
                                    el.child(empty_state(
                                        "未找到匹配项",
                                        "试试更短的关键词、拼音全拼或首字母",
                                    ))
                                })
                                .when(!is_results_empty, |el| {
                                    let list = v_virtual_list(
                                        view_entity,
                                        "search-results-vlist",
                                        item_sizes,
                                        move |this, range, _window, cx| {
                                            if this.mode == SearchMode::Full
                                                && this
                                                    .browse
                                                    .should_prefetch(range.end, this.results.len())
                                            {
                                                let weak = cx.entity().downgrade();
                                                let session_id = this.browse.session_id;
                                                let end = range.end;
                                                cx.defer(move |cx| {
                                                    let _ = weak.update(cx, |this, cx| {
                                                        if this.browse.session_id == session_id
                                                            && this.browse.should_prefetch(
                                                                end,
                                                                this.results.len(),
                                                            )
                                                        {
                                                            this.schedule_full_page(
                                                                false, false, cx,
                                                            );
                                                        }
                                                    });
                                                });
                                            }
                                            let mut rows = Vec::with_capacity(range.len());
                                            for idx in range {
                                                if let Some(item) = this.results.get(idx).cloned() {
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
                                    .track_scroll(&self.result_scroll)
                                    .opacity(if show_loading_indicator { 0.78 } else { 1.0 });
                                    let wrapper = div()
                                        .id("search-results-list-container")
                                        .flex_1()
                                        .min_h_0()
                                        .size_full()
                                        .flex()
                                        .flex_col()
                                        .child(list);
                                    if results_anim_gen > 0 {
                                        el.child(
                                            wrapper.with_animation(
                                                ("search-results-enter", results_anim_gen),
                                                Animation::new(MOTION_FAST)
                                                    .with_easing(ease_out_quint()),
                                                |el, delta| {
                                                    el.opacity(0.72 + 0.28 * delta)
                                                        .pt(px((1.0 - delta) * 4.0))
                                                },
                                            ),
                                        )
                                    } else {
                                        el.child(wrapper)
                                    }
                                }),
                        ),
                    )
                    // Right preview panel (Full mode, auto-hidden when preview module is inactive)
                    .when(preview_visible, |el| {
                        el.child(self.render_preview_panel(selected_entry, window, cx))
                    })
                    .with_animation(
                        ("search-body-enter", show_anim_gen),
                        Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()),
                        |el, delta| el.opacity(0.88 + 0.12 * delta).mt(px((1.0 - delta) * 4.0)),
                    ),
            )
            .when(is_full && self.browse.failed, |el| {
                el.child(div().px_3().py_1().child(
                    ghost_button("search-page-retry", "重试加载", cx).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.schedule_full_page(this.browse.cursor().is_none(), false, cx);
                        },
                    )),
                ))
            })
            // Bottom status bar
            .child(
                StatusBar::new()
                    .left(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .when_some(status_dot, |el, dot| el.child(dot))
                            .child(status_left),
                    )
                    .when(is_full, |bar| {
                        bar.right("↑↓ 选择 · Enter 打开 · 右键 菜单 · Esc 收起")
                    }),
            )
            // Hosted context menu popup layer (rendered last for top-most deferred priority)
            .when_some(active_menu, |el, (menu_gen, pos, menu)| {
                let scroll_blocker = div()
                    .w(window.bounds().size.width)
                    .h(window.bounds().size.height)
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation());
                el.child(
                    deferred(
                        anchored().child(
                            scroll_blocker.child(
                                anchored()
                                    .position(pos)
                                    .snap_to_window_with_margin(px(8.0))
                                    .anchor(Anchor::TopLeft)
                                    .child(
                                        div()
                                            .id(("search-ctx-menu-anim", menu_gen))
                                            .child(menu)
                                            .with_animation(
                                                ("search-ctx-menu-enter", menu_gen),
                                                Animation::new(MOTION_FAST)
                                                    .with_easing(ease_out_quint()),
                                                |el, delta| {
                                                    el.opacity(delta).mt(px((1.0 - delta) * 6.0))
                                                },
                                            ),
                                    ),
                            ),
                        ),
                    )
                    .with_priority(gpui_kit::base::POPUP_PRIORITY),
                )
            })
    }
}

impl SearchView {
    fn trim_app_icon_cache(&mut self, max_entries: usize, cx: &mut App) {
        while self.app_icon_cache.len() > max_entries {
            let Some(oldest) = self.app_icon_order.pop_front() else {
                for (_, slot) in self.app_icon_cache.drain() {
                    if let Some(source) = slot {
                        release_image(&source, cx);
                    }
                }
                break;
            };
            if let Some(Some(source)) = self.app_icon_cache.remove(&oldest) {
                release_image(&source, cx);
            }
        }
        self.app_icon_order
            .retain(|key| self.app_icon_cache.contains_key(key));
        self.app_icon_cache.shrink_to_fit();
        self.app_icon_order.shrink_to_fit();
    }

    fn insert_app_icon_cache(&mut self, path: String, source: Option<ImageSource>, cx: &mut App) {
        if let Some(source) = &source {
            claim_image(source, cx);
        }
        if let Some(slot) = self.app_icon_cache.get_mut(&path) {
            if let Some(previous) = std::mem::replace(slot, source) {
                release_image(&previous, cx);
            }
            return;
        }
        while self.app_icon_cache.len() >= APP_ICON_CACHE_MAX_ENTRIES {
            let Some(oldest) = self.app_icon_order.pop_front() else {
                for source in self.app_icon_cache.values().flatten() {
                    release_image(source, cx);
                }
                self.app_icon_cache.clear();
                break;
            };
            if let Some(Some(source)) = self.app_icon_cache.remove(&oldest) {
                release_image(&source, cx);
            }
        }
        self.app_icon_order.push_back(path.clone());
        self.app_icon_cache.insert(path, source);
    }

    fn queue_app_icon_fetch(&mut self, path: String, cx: &mut Context<Self>) {
        if self.app_icon_inflight.len() >= 16
            || self.app_icon_cache.contains_key(&path)
            || !self.app_icon_inflight.insert(path.clone())
        {
            return;
        }
        let thumbnails = Arc::clone(&self.controller.services().thumbnails);
        let weak = cx.entity().downgrade();
        let path_bg = path.clone();
        cx.spawn(async move |_, cx| {
            let bg = cx.background_executor().spawn(async move {
                thumbnails.file_icon_png(Path::new(&path_bg), APP_ICON_SIZE_PX)
            });
            let loaded = match bg.await {
                Ok(Some(bytes)) if !bytes.is_empty() => Some(image_source_from_png_bytes(&bytes)),
                Ok(_) => None,
                Err(err) => {
                    tracing::debug!(path = %path, error = %err, "failed to extract shell icon");
                    None
                }
            };
            let _ = weak.update(cx, |this, cx| {
                this.app_icon_inflight.remove(&path);
                this.insert_app_icon_cache(path, loaded, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn queue_shell_app_icon_fetch(
        &mut self,
        cache_key: String,
        aumid: String,
        cx: &mut Context<Self>,
    ) {
        if self.app_icon_inflight.len() >= 16
            || self.app_icon_cache.contains_key(&cache_key)
            || !self.app_icon_inflight.insert(cache_key.clone())
        {
            return;
        }
        let thumbnails = Arc::clone(&self.controller.services().thumbnails);
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let bg = cx
                .background_executor()
                .spawn(async move { thumbnails.shell_app_icon_png(&aumid, APP_ICON_SIZE_PX) });
            let loaded = match bg.await {
                Ok(Some(bytes)) if !bytes.is_empty() => Some(image_source_from_png_bytes(&bytes)),
                Ok(_) => None,
                Err(err) => {
                    tracing::debug!(error = %err, "failed to extract shell app icon");
                    None
                }
            };
            let _ = weak.update(cx, |this, cx| {
                this.app_icon_inflight.remove(&cache_key);
                this.insert_app_icon_cache(cache_key, loaded, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn render_result_row(
        &mut self,
        idx: usize,
        row: SearchRow,
        path_max_chars: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let SearchRow {
            item,
            title_highlights,
        } = row;
        let theme = cx.theme();
        let bg = theme.background;
        let surface = theme.secondary;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let accent = theme.primary;

        let generation = self.query_gen.requested;
        let selected = idx == self.selected_idx;
        let hovered = self.hovered_idx == Some(idx);
        let row_bg = if selected {
            accent.opacity(0.14)
        } else if hovered {
            surface
        } else {
            bg
        };
        let tile_px = (30.0 * (self.result_row_height / RESULT_ROW_HEIGHT).max(1.0))
            .round()
            .clamp(28.0, 40.0);
        let icon_tile: AnyElement = if let Some(ref entry) = item.file_entry {
            let is_app = entry.category == FileCategory::App;
            let image_src = if should_extract_shell_icon(entry) {
                match self.app_icon_cache.get(&entry.path) {
                    Some(cached) => cached.clone(),
                    None => {
                        self.queue_app_icon_fetch(entry.path.clone(), cx);
                        None
                    }
                }
            } else {
                None
            };
            file_icon_tile(
                ("result-icon", idx),
                &entry.extension,
                entry.is_dir,
                is_app,
                image_src,
                tile_px,
                cx,
            )
        } else if let Some(aumid) = shell_app_aumid_from_item(&item) {
            let image_src = match self.app_icon_cache.get(&item.id) {
                Some(cached) => cached.clone(),
                None => {
                    self.queue_shell_app_icon_fetch(item.id.clone(), aumid.to_owned(), cx);
                    None
                }
            };
            file_icon_tile(
                ("result-icon", idx),
                "",
                false,
                true,
                image_src,
                tile_px,
                cx,
            )
        } else {
            plugin_icon_tile(
                ("result-icon", idx),
                item.icon_key.as_deref(),
                None,
                item.is_top_row || selected,
                tile_px,
                cx,
            )
            .into_any_element()
        };
        let subtitle = truncate_middle_path(&item.subtitle, path_max_chars);
        let context_menu_target = if let Some(entry) = &item.file_entry {
            ResultContextMenuTarget::File(entry.clone())
        } else if shell_app_aumid_from_item(&item).is_some() {
            ResultContextMenuTarget::Shell {
                key: item.id.clone(),
            }
        } else if !item.secondary_actions.is_empty() || item.command_id.is_some() {
            ResultContextMenuTarget::Command {
                secondary_actions: item.secondary_actions.clone(),
                command_id: item.command_id.clone(),
                payload: item.payload.clone(),
            }
        } else {
            ResultContextMenuTarget::None
        };

        div()
            .w_full()
            .h(px(self.result_row_height))
            .px_2()
            .pb_1()
            .child(
                div()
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
                        if !this.query_gen.accepts(generation) {
                            return;
                        }
                        this.select_index(idx, cx);
                        if ev.click_count() >= 2 {
                            this.activate_selected(cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            if !this.query_gen.accepts(generation) {
                                return;
                            }
                            let target = context_menu_target.clone();
                            if matches!(target, ResultContextMenuTarget::None) {
                                return;
                            }
                            cx.stop_propagation();
                            this.select_index(idx, cx);
                            match target {
                                ResultContextMenuTarget::File(entry) => {
                                    this.open_context_menu(
                                        entry,
                                        generation,
                                        ev.position,
                                        window,
                                        cx,
                                    );
                                }
                                ResultContextMenuTarget::Shell { key } => {
                                    this.open_shell_app_context_menu(
                                        key,
                                        generation,
                                        ev.position,
                                        window,
                                        cx,
                                    );
                                }
                                ResultContextMenuTarget::Command {
                                    secondary_actions,
                                    command_id,
                                    payload,
                                } => {
                                    this.open_command_context_menu(
                                        secondary_actions,
                                        command_id.map(|id| (id, payload)),
                                        generation,
                                        ev.position,
                                        window,
                                        cx,
                                    );
                                }
                                ResultContextMenuTarget::None => {}
                            }
                        }),
                    )
                    .child(icon_tile)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(if title_highlights.is_empty() {
                                Label::new(item.title)
                                    .id(("result-title", idx))
                                    .text_sm()
                                    .text_color(fg)
                                    .into_any_element()
                            } else {
                                let title = SharedString::from(item.title);
                                let style = HighlightStyle {
                                    color: Some(cx.theme().list_highlight_foreground),
                                    font_weight: Some(FontWeight::SEMIBOLD),
                                    ..Default::default()
                                };
                                div()
                                    .id(("result-title", idx))
                                    .role(Role::Label)
                                    .aria_value(title.clone())
                                    .text_sm()
                                    .text_color(fg)
                                    .max_w_full()
                                    .truncate()
                                    .child(StyledText::new(title).with_highlights(
                                        title_highlights.into_iter().map(|range| (range, style)),
                                    ))
                                    .into_any_element()
                            })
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
                    ),
            )
            .into_any_element()
    }

    fn render_preview_panel(
        &self,
        selected_entry: Option<FileEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let generation = self.query_gen.requested;
        let preview_generation = self.preview_gen;
        let theme = cx.theme();
        let tokens = design_tokens(cx);
        let bg = theme.background;
        let surface = theme.secondary;
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        div()
            .id("preview-panel")
            .w(px(300.0))
            .flex_shrink_0()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .border_l_1()
            .border_color(border)
            .p_3p5()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                Label::new("预览与详情")
                    .id("preview-panel-heading")
                    .text_sm()
                    .text_color(fg),
            )
            .child(match selected_entry {
                None => empty_state("未选择结果", "选择一条结果查看详情").into_any_element(),
                Some(entry) => {
                    let open_entry = entry.clone();
                    let reveal_entry = entry.clone();
                    let preview_body = self.render_preview_body(&entry, window, cx);
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .w_full()
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            div()
                                .id("preview-content-card")
                                .flex_1()
                                .min_w_0()
                                .min_h_0()
                                .w_full()
                                .rounded(px(tokens.card_radius))
                                .bg(surface.opacity(0.65))
                                .border_1()
                                .border_color(border)
                                .p_2p5()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .id("preview-content-box")
                                        .flex_1()
                                        .min_w_0()
                                        .min_h_0()
                                        .w_full()
                                        .overflow_hidden()
                                        .overflow_y_scrollbar()
                                        .child(preview_body),
                                ),
                        )
                        .child(separator())
                        .child(
                            div()
                                .min_w_0()
                                .w_full()
                                .overflow_hidden()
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
                                    primary_button("preview-open-btn", "打开", cx)
                                        .small()
                                        .flex_1()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this.preview_gen != preview_generation {
                                                return;
                                            }
                                            this.run_context_action(
                                                generation,
                                                CMD_FILE_OPEN,
                                                &open_entry,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    tonal_button("preview-reveal-btn", "打开所在位置", cx)
                                        .small()
                                        .flex_1()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this.preview_gen != preview_generation {
                                                return;
                                            }
                                            this.run_context_action(
                                                generation,
                                                CMD_FILE_REVEAL,
                                                &reveal_entry,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .into_any_element()
                }
            })
            .with_animation(
                ("search-preview-enter", preview_generation),
                Animation::new(MOTION_NORMAL).with_easing(ease_out_quint()),
                |el, delta| el.opacity(delta),
            )
    }

    fn render_preview_body(
        &self,
        entry: &FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let fg = cx.theme().foreground;
        let mono_font = cx.theme().mono_font_family.clone();

        if !self.preview_active {
            return Label::new("预览模块未启用，仅显示基础元信息。")
                .id("preview-disabled-label")
                .text_xs()
                .text_color(muted)
                .into_any_element();
        }

        if let Some(ref custom_id) = self.active_custom_preview_id {
            let factory = {
                let services = self.controller.services();
                let mgr = services.ext_manager.read();
                services
                    .ui_contributions
                    .read()
                    .preview_view_by_id(custom_id)
                    .filter(|f| mgr.is_active(f.extension_id()))
            };
            if let Some(factory) = factory {
                return div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .child(factory.render_preview(entry, window, cx))
                    .into_any_element();
            }
        }

        if let Some(ref stream) = self.text_stream {
            return self.render_text_stream(stream, mono_font, fg, muted, cx);
        }

        if let Some(ref err) = self.preview_error {
            return div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .whitespace_normal()
                .child(
                    Label::new(format!("预览失败：{err}"))
                        .id("preview-error-label")
                        .text_xs()
                        .text_color(muted),
                )
                .into_any_element();
        }

        let img_id = SharedString::from(format!("preview-img-{}", self.preview_gen));
        let md_id = SharedString::from(format!("preview-md-{}", self.preview_gen));
        match &self.preview_content {
            Some(PreviewContent::Text { text, language }) => {
                let snippet = truncate_utf8_prefix(text, MAX_PREVIEW_TEXT_BYTES);
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .when_some(language.clone(), |el, lang| {
                        el.child(div().flex().child(chip(lang, false, cx)))
                    })
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_normal()
                            .text_xs()
                            .font_family(mono_font)
                            .text_color(fg)
                            .child(snippet),
                    )
                    .into_any_element()
            }
            Some(PreviewContent::Markdown(md)) => {
                let snippet = truncate_utf8_prefix(md, MAX_PREVIEW_TEXT_BYTES);
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_normal()
                    .text_xs()
                    .text_color(fg)
                    .child(TextView::markdown(md_id, snippet).selectable(true))
                    .into_any_element()
            }
            Some(PreviewContent::Image {
                path,
                width,
                height,
            }) => {
                let dims_label = match (width, height) {
                    (Some(w), Some(h)) => Some(format!("尺寸：{w} × {h}")),
                    _ => None,
                };
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        img(PathBuf::from(path))
                            .id(img_id)
                            .w_full()
                            .h(px(220.0))
                            .object_fit(ObjectFit::Contain)
                            .with_fallback(move || {
                                Label::new("图片无法加载或格式已损坏")
                                    .id("preview-image-fallback")
                                    .text_xs()
                                    .text_color(muted)
                                    .into_any_element()
                            }),
                    )
                    .when_some(dims_label, |el, dims| {
                        el.child(
                            Label::new(dims)
                                .id("preview-image-dims")
                                .text_xs()
                                .text_color(muted),
                        )
                    })
                    .into_any_element()
            }
            Some(PreviewContent::ImageThumbnail { width, height, .. }) => {
                let dims_label = match (width, height) {
                    (Some(w), Some(h)) => Some(format!("尺寸：{w} × {h}")),
                    _ => None,
                };
                let body = match self.cached_preview_image.clone() {
                    Some(source) => img(source)
                        .id(img_id)
                        .w_full()
                        .h(px(220.0))
                        .object_fit(ObjectFit::Contain)
                        .with_fallback(move || {
                            Label::new("缩略图无法加载或格式已损坏")
                                .id("preview-thumb-fallback")
                                .text_xs()
                                .text_color(muted)
                                .into_any_element()
                        })
                        .into_any_element(),
                    None => Label::new("缩略图暂不可用")
                        .id("preview-thumb-missing")
                        .text_xs()
                        .text_color(muted)
                        .into_any_element(),
                };
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(body)
                    .when_some(dims_label, |el, dims| {
                        el.child(
                            Label::new(dims)
                                .id("preview-thumb-dims")
                                .text_xs()
                                .text_color(muted),
                        )
                    })
                    .into_any_element()
            }
            Some(PreviewContent::ImagePath(path)) => img(PathBuf::from(path))
                .id(img_id)
                .w_full()
                .h(px(220.0))
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || {
                    Label::new("图片无法加载或格式已损坏")
                        .id("preview-image-path-fallback")
                        .text_xs()
                        .text_color(muted)
                        .into_any_element()
                })
                .into_any_element(),
            Some(PreviewContent::MetadataOnly) => Label::new("此文件类型仅展示元信息。")
                .id("preview-metadata-only-label")
                .text_xs()
                .text_color(muted)
                .into_any_element(),
            None => Label::new("当前格式暂不支持内置预览，可通过插件支持；下方已展示基础元信息。")
                .id("preview-unsupported-label")
                .text_xs()
                .text_color(muted)
                .into_any_element(),
        }
    }

    fn render_text_stream(
        &self,
        stream: &TextStreamState,
        mono_font: SharedString,
        fg: Hsla,
        muted: Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let generation = self.preview_gen;
        let first_offset = stream.first_offset();
        let loaded_end = stream.loaded_end();
        let total_size = stream.total_size;
        let is_eof = stream.is_eof();
        let loading_next = stream.loading_next;
        let dropped_prefix = stream.dropped_prefix;
        let pct = if total_size > 0 {
            ((loaded_end as f64 / total_size as f64) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            100.0
        };
        let range_label = format!(
            "已加载 {} – {} / {}",
            format_bytes(first_offset),
            format_bytes(loaded_end),
            format_bytes(total_size)
        );

        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .when_some(stream.language.clone(), |el, lang| {
                        el.child(chip(lang, false, cx))
                    })
                    .child(
                        Label::new(range_label)
                            .id("preview-stream-range")
                            .text_xs()
                            .text_color(muted),
                    ),
            )
            .when(dropped_prefix, |el| {
                el.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .child(
                            Label::new("已释放前序内容")
                                .id("preview-stream-dropped")
                                .text_xs()
                                .text_color(muted),
                        )
                        .child(
                            ghost_button("preview-stream-top-btn", "回到开头", cx)
                                .xsmall()
                                .disabled(loading_next)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.preview_gen != generation {
                                        return;
                                    }
                                    this.load_text_chunk(true, cx);
                                })),
                        ),
                )
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_0()
                    .children(stream.chunks.iter().enumerate().map(|(c_idx, chunk)| {
                        div()
                            .id(("preview-stream-chunk", c_idx))
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_normal()
                            .text_xs()
                            .font_family(mono_font.clone())
                            .text_color(fg)
                            .child(chunk.text.clone())
                    })),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .pt_1()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .when_some(self.preview_error.as_ref(), |el, error| {
                        el.child(
                            Label::new(format!("读取失败：{error}，请重试"))
                                .id("preview-stream-error")
                                .text_xs()
                                .text_color(muted),
                        )
                    })
                    .when(total_size > 0, |el| {
                        el.child(progress_bar("preview-stream-progress", pct))
                    })
                    .child(if !is_eof {
                        tonal_button(
                            "preview-stream-more-btn",
                            if loading_next {
                                "加载中…"
                            } else {
                                "加载后续"
                            },
                            cx,
                        )
                        .small()
                        .w_full()
                        .disabled(loading_next)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.preview_gen != generation {
                                return;
                            }
                            this.load_text_chunk(false, cx);
                        }))
                        .into_any_element()
                    } else {
                        Label::new("已到达文件末尾")
                            .id("preview-stream-eof")
                            .text_xs()
                            .text_color(muted)
                            .into_any_element()
                    }),
            )
            .into_any_element()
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

#[cfg(test)]
mod tests {
    use super::ResultGeneration;

    #[test]
    fn stale_rows_are_rejected_during_debounce_and_after_replacement() {
        let mut query = ResultGeneration::default();
        query.request(10);
        assert!(query.publish(10));
        assert!(query.accepts(10));
        query.request(11);
        assert!(!query.accepts(10));
        assert!(!query.accepts(11));
        assert!(!query.publish(10));
        assert!(query.publish(11));
        assert!(!query.accepts(10));
        assert!(query.accepts(11));
        assert!(!query.publish(10));
        assert!(query.accepts(11));
    }
}

#[cfg(test)]
mod phase_m3_search_window_tests {
    use super::{
        APP_ICON_CACHE_HIDDEN_LIMIT, APP_ICON_CACHE_MAX_ENTRIES, should_auto_clear_query,
        should_destroy_search_window_on_idle,
    };
    use std::time::Duration;

    #[test]
    fn app_icon_cache_budget_constants_match_spec() {
        assert_eq!(APP_ICON_CACHE_MAX_ENTRIES, 96);
        assert_eq!(APP_ICON_CACHE_HIDDEN_LIMIT, 32);
    }

    #[test]
    fn hidden_auto_clear_still_respects_search_auto_clear_secs_semantics() {
        // hide() keeps query_text and selected_category until auto-clear timer elapses;
        // disabled auto-clear (None) never clears, and Some(secs) only clears after elapsed >= secs.
        assert!(!should_auto_clear_query(
            Some(Duration::from_secs(600)),
            None,
            true
        ));
        assert!(!should_auto_clear_query(
            Some(Duration::from_secs(10)),
            Some(30),
            true
        ));
        assert!(should_auto_clear_query(
            Some(Duration::from_secs(30)),
            Some(30),
            true
        ));
        // If the query state was already cleared (not clearable), auto-clear must not fire again.
        assert!(!should_auto_clear_query(
            Some(Duration::from_secs(60)),
            Some(30),
            false
        ));
    }

    #[test]
    fn destroy_search_window_on_idle_boundaries() {
        // Smoke mode never destroys the window even when timeout has elapsed (or is zero).
        assert!(!should_destroy_search_window_on_idle(
            Some(Duration::from_secs(600)),
            Some(0),
            true
        ));
        assert!(!should_destroy_search_window_on_idle(
            Some(Duration::from_secs(60)),
            Some(30),
            true
        ));

        // None settings or None elapsed never destroy.
        assert!(!should_destroy_search_window_on_idle(None, Some(0), false));
        assert!(!should_destroy_search_window_on_idle(None, Some(30), false));
        assert!(!should_destroy_search_window_on_idle(
            Some(Duration::from_secs(10_000)),
            None,
            false
        ));

        // Zero timeout destroys immediately once hidden; other timeouts compare inclusive boundary.
        assert!(should_destroy_search_window_on_idle(
            Some(Duration::ZERO),
            Some(0),
            false
        ));
        assert!(!should_destroy_search_window_on_idle(
            Some(Duration::from_secs(30) - Duration::from_millis(1)),
            Some(30),
            false
        ));
        assert!(should_destroy_search_window_on_idle(
            Some(Duration::from_secs(30)),
            Some(30),
            false
        ));
        assert!(should_destroy_search_window_on_idle(
            Some(Duration::from_secs(31)),
            Some(30),
            false
        ));
    }
}
