//! Standalone capture window contributions and their request lifecycle.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonRounded};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Context, DisplayId,
    ElementId, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString,
    Styled as _, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
    div, open_window, point, px, size,
};
use nianova_ext_sdk::{
    ClipboardPayload, HostFileExporter, NianovaError, OCR_ENGINE_SYSTEM, OCR_LANGUAGE_AUTO,
    OcrEngineStatus, OcrStatusSubscription, Result, ScreenMonitor, ScreenPoint, ScreenRect,
    ScreenSnapshot,
};
use nianova_ui_sdk::design::{
    design_tokens, ghost_button, outlined_card, progress_bar, secondary_button, section_header,
    separator, setting_row, status_badge, tonal_button,
};
use nianova_ui_sdk::{
    ExtensionUiContext, SettingsPanelFactory, WindowCornerPreference, WindowSlotContext,
    WindowSlotFactory, prompt_save_png,
};
use parking_lot::Mutex;
use rayon::prelude::*;

use crate::ocr_window::{
    ModelAction, OcrWindowAnchor, download_progress_percent, format_mb, ocr_engine_status_label,
    open_ocr_window,
};
use crate::overlay::{OverlaySession, OverlayView, display_images};
use crate::pin::{PinAnchor, PreparedPin, open_pin};
use crate::scroll::ScrollCapture;
use crate::{
    CMD_CAPTURE_PIN, CMD_CAPTURE_PIN_IMAGE, CMD_CAPTURE_START, CaptureRuntime, CaptureService,
    EXT_CAPTURE_ID, Editor, LongCaptureMode, SETTING_HIDE_OWN_WINDOWS_KEY,
    SETTING_LONG_CAPTURE_MODE_KEY, SETTING_OCR_AUTO_COPY_KEY, SETTING_OCR_ENGINE_KEY,
    SETTING_OCR_LANGUAGE_KEY, compose_png, crop_for_ocr, decode_png_for_ocr, load_image_png,
};

/// Shared coordinator for the plugin's capture windows and active selection.
pub struct CaptureWindows {
    service: Arc<CaptureService>,
    state: Mutex<WindowState>,
    scroll: Mutex<Option<Arc<ScrollCapture>>>,
    scroll_worker: Mutex<()>,
    pins: Mutex<PinState<AnyWindowHandle>>,
    ocr_windows: Mutex<PinState<AnyWindowHandle>>,
}

#[derive(Default)]
struct WindowState {
    lifetime: RequestLifetime,
    session: Option<Arc<OverlaySession>>,
    starting_scroll: Option<Arc<ScrollCapture>>,
    windows: Vec<AnyWindowHandle>,
    next_export: u64,
    active_renders: usize,
}

/// Tracks background rasterization work (preview or export) that may touch `FONTS`.
pub(crate) struct FontRenderGuard {
    owner: Arc<CaptureWindows>,
}

impl FontRenderGuard {
    pub(crate) fn new(owner: &Arc<CaptureWindows>) -> Self {
        owner.state.lock().active_renders += 1;
        Self {
            owner: Arc::clone(owner),
        }
    }
}

impl Drop for FontRenderGuard {
    fn drop(&mut self) {
        let idle = {
            let mut state = self.owner.state.lock();
            state.active_renders = state.active_renders.saturating_sub(1);
            state.active_renders == 0 && state.session.is_none()
        };
        if idle {
            crate::compose::release_font_cache();
        }
    }
}

struct PinState<T> {
    next: u64,
    pending: BTreeSet<u64>,
    windows: BTreeMap<u64, T>,
}

impl<T> Default for PinState<T> {
    fn default() -> Self {
        Self {
            next: 0,
            pending: BTreeSet::new(),
            windows: BTreeMap::new(),
        }
    }
}

impl<T> PinState<T> {
    fn start(&mut self) -> u64 {
        self.next += 1;
        self.pending.insert(self.next);
        self.next
    }

    fn is_pending(&self, id: u64) -> bool {
        self.pending.contains(&id)
    }

    fn open(&mut self, id: u64, handle: T) -> bool {
        if !self.pending.remove(&id) {
            return false;
        }
        self.windows.insert(id, handle);
        true
    }

    fn remove(&mut self, id: u64) {
        self.pending.remove(&id);
        self.windows.remove(&id);
    }

    fn close_all(&mut self) -> impl Iterator<Item = T> + use<T> {
        self.pending.clear();
        std::mem::take(&mut self.windows).into_values()
    }
}

#[derive(Default)]
struct RequestLifetime {
    next: u64,
    pending: Option<u64>,
    cancelled: bool,
}

impl RequestLifetime {
    fn start(&mut self) -> Option<u64> {
        if self.pending.is_some() {
            return None;
        }
        self.next += 1;
        self.cancelled = false;
        self.pending = Some(self.next);
        self.pending
    }

    fn is_current(&self, id: u64) -> bool {
        self.pending == Some(id) && !self.cancelled
    }

    fn cancel(&mut self) {
        self.cancelled = true;
    }

    fn finish(&mut self, id: u64) {
        if self.pending == Some(id) {
            self.pending = None;
        }
    }
}

/// A frozen copy of the selected region and its edits, tied to one export request.
pub struct SelectionExport {
    pub request_id: u64,
    pub desktop: Arc<ScreenSnapshot>,
    pub editor: Editor,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExportResult {
    Stale,
    KeepOpen,
    Close,
}

#[derive(Clone, Copy)]
pub(crate) enum ExportDestination {
    Clipboard,
    Save,
}

struct SelectionFileExporter {
    owner: Arc<CaptureWindows>,
    request: u64,
    writer: Arc<dyn HostFileExporter>,
}

impl HostFileExporter for SelectionFileExporter {
    fn write_export(&self, path: &std::path::Path, bytes: &[u8]) -> Result<()> {
        if !self.owner.is_current_selection_export(self.request) {
            return Err(NianovaError::PermissionDenied("截图保存已取消".into()));
        }
        self.writer.write_export(path, bytes)
    }
}

impl CaptureWindows {
    pub fn new(service: Arc<CaptureService>) -> Arc<Self> {
        Arc::new(Self {
            service,
            state: Mutex::new(WindowState::default()),
            scroll: Mutex::new(None),
            scroll_worker: Mutex::new(()),
            pins: Mutex::new(PinState::default()),
            ocr_windows: Mutex::new(PinState::default()),
        })
    }

    fn start(self: &Arc<Self>, context: &WindowSlotContext, cx: &mut App) -> Result<()> {
        let runtime = self
            .service
            .runtime()
            .filter(|runtime| runtime.is_active())
            .ok_or_else(|| NianovaError::PermissionDenied("截图插件尚未启用".into()))?;
        if self.state.lock().starting_scroll.is_some() {
            return Ok(());
        }
        self.close_long_capture(None, cx);
        let mut state = self.state.lock();
        if state.session.is_some() {
            let windows = state.windows.clone();
            drop(state);
            let actions = Arc::clone(&context.window_actions);
            cx.defer(move |cx| {
                let active = windows.iter().any(|handle| {
                    handle
                        .update(cx, |_, window, _| window.is_window_active())
                        .unwrap_or(false)
                });
                if !active && let Some(handle) = windows.first() {
                    let _ = handle.update(cx, |_, window, cx| {
                        actions.force_foreground_window(window, cx)
                    });
                }
            });
            return Ok(());
        }
        let Some(id) = state.lifetime.start() else {
            return Ok(());
        };
        drop(state);
        let owner = Arc::clone(self);
        let context = context.clone();
        // Keep this driver alive through visibility cleanup, including after cancellation.
        cx.spawn(async move |cx| {
            let result = owner.open_overlays(id, &runtime, &context, cx).await;
            let current = owner.is_opening(id, &runtime);
            if let Err(error) = result {
                cx.update(|cx| owner.close_overlay(Some(id), cx));
                if current {
                    runtime.notifier.notify(&format!("截图失败：{error}"));
                }
            }
            owner.state.lock().lifetime.finish(id);
        })
        .detach();
        Ok(())
    }

    pub(crate) fn start_long_capture(
        self: &Arc<Self>,
        overlay: &Arc<OverlaySession>,
        monitor: ScreenMonitor,
        region: ScreenRect,
        cx: &mut App,
    ) {
        {
            let state = self.state.lock();
            if !overlay.runtime.is_active()
                || state.starting_scroll.is_some()
                || !state
                    .session
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, overlay))
            {
                return;
            }
            // The handoff must see a stable window list, including in-flight native shows.
            if state.lifetime.is_current(overlay.id) {
                drop(state);
                overlay
                    .set_long_capture_pending(false, Some("正在准备其他显示器，请稍后重试".into()));
                self.refresh_overlays(cx);
                return;
            }
        }
        self.close_long_capture(None, cx);
        let target = overlay.long_capture_target_window(region);
        let capture = Arc::new(
            ScrollCapture::with_mode(
                Arc::clone(&overlay.runtime),
                overlay.context.clone(),
                monitor,
                region,
                self.service.long_capture_mode(),
            )
            .with_target_window(target),
        );
        *self.scroll.lock() = Some(Arc::clone(&capture));
        self.state.lock().starting_scroll = Some(Arc::clone(&capture));
        overlay.set_long_capture_pending(true, Some("正在准备长截图…".into()));
        self.refresh_overlays(cx);
        let owner = Arc::clone(self);
        cx.defer(move |cx| capture.open(owner, cx));
    }

    pub(crate) fn long_capture_overlays(
        &self,
        expected: &ScrollCapture,
    ) -> Option<Vec<AnyWindowHandle>> {
        let state = self.state.lock();
        state
            .starting_scroll
            .as_deref()
            .is_some_and(|capture| std::ptr::eq(capture, expected))
            .then(|| state.windows.clone())
    }

    pub(crate) fn try_scroll_worker(&self) -> Result<parking_lot::MutexGuard<'_, ()>> {
        self.scroll_worker
            .try_lock()
            .ok_or_else(|| NianovaError::Conflict("上一轮长截图仍在释放采集资源".into()))
    }

    pub(crate) fn commit_long_capture(&self, expected: &ScrollCapture, cx: &mut App) -> bool {
        if expected.is_cancelled() {
            return false;
        }
        let id = {
            let mut state = self.state.lock();
            if !state
                .starting_scroll
                .as_deref()
                .is_some_and(|capture| std::ptr::eq(capture, expected))
            {
                return false;
            }
            let Some(id) = state.session.as_ref().map(|session| session.id) else {
                return false;
            };
            state.starting_scroll = None;
            id
        };
        self.close_overlay(Some(id), cx);
        true
    }

    pub(crate) fn restore_long_capture(
        &self,
        expected: &ScrollCapture,
        feedback: Option<String>,
        cx: &mut App,
    ) {
        let session = {
            let mut state = self.state.lock();
            if !state
                .starting_scroll
                .as_deref()
                .is_some_and(|capture| std::ptr::eq(capture, expected))
            {
                return;
            }
            state.starting_scroll = None;
            state.session.clone()
        };
        if let Some(session) = session.filter(|session| session.runtime.is_active()) {
            session.set_long_capture_pending(false, feedback);
            self.refresh_overlays(cx);
        }
    }

    pub(crate) fn close_long_capture(&self, expected: Option<&ScrollCapture>, cx: &mut App) {
        let mut slot = self.scroll.lock();
        if let Some(expected) = expected
            && !slot
                .as_ref()
                .is_some_and(|capture| std::ptr::eq(capture.as_ref(), expected))
        {
            return;
        }
        let capture = slot.take();
        drop(slot);
        if let Some(capture) = capture {
            capture.cancel(cx);
        }
    }

    pub(crate) fn pin_scroll_image(
        self: &Arc<Self>,
        image: crate::CaptureImage,
        capture: Arc<ScrollCapture>,
        anchor: PinAnchor,
        runtime: Arc<CaptureRuntime>,
        context: WindowSlotContext,
        cx: &mut App,
    ) -> Task<Result<bool>> {
        let request = self.pins.lock().start();
        let owner = Arc::clone(self);
        let prepare = cx
            .background_executor()
            .spawn(async move { PreparedPin::new(image) });
        cx.spawn(async move |cx| {
            let result = match prepare.await {
                Ok(pin) if !capture.is_cancelled() => {
                    owner
                        .show_prepared_pin(pin, Some(anchor), runtime, &context, request, cx)
                        .await
                }
                Ok(_) => Ok(false),
                Err(error) => Err(error),
            };
            if !matches!(result, Ok(true)) {
                owner.forget_pin(request);
            }
            result
        })
    }

    fn is_opening(&self, id: u64, runtime: &CaptureRuntime) -> bool {
        runtime.is_active() && self.state.lock().lifetime.is_current(id)
    }

    async fn open_overlays(
        self: &Arc<Self>,
        id: u64,
        runtime: &Arc<CaptureRuntime>,
        context: &WindowSlotContext,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if !self.is_opening(id, runtime) {
            return Ok(());
        }
        let start = Instant::now();
        tracing::debug!(request = id, "capture overlay request started");
        let hide_own_windows = self.service.hide_own_windows();
        let restore = if hide_own_windows {
            Some(
                cx.update(|cx| context.window_actions.hide_for_desktop_capture(cx))
                    .await?,
            )
        } else {
            // Drain any pending window removal (such as a closing TrayPopover) without hiding
            // visible Nianova windows, so the desktop freezes exactly as seen on screen.
            cx.foreground_executor().spawn(async {}).await;
            None
        };
        let elapsed = || start.elapsed().as_millis() as u64;
        tracing::debug!(
            request = id,
            elapsed_ms = elapsed(),
            hide_own_windows,
            "capture visibility prepared"
        );
        let captured = if self.is_opening(id, runtime) {
            let backend = Arc::clone(&runtime.screen_capture);
            cx.background_executor()
                .spawn(async move { backend.capture_desktop() })
                .await
                .map(Some)
        } else {
            Ok(None)
        };
        tracing::debug!(
            request = id,
            elapsed_ms = elapsed(),
            success = captured.is_ok(),
            "desktop capture returned"
        );
        // Restore capture exclusion / visibility before presenting a new topmost overlay.
        if let Some(restore) = restore {
            cx.update(restore).await;
        }
        let Some(desktop) = captured? else {
            return Ok(());
        };
        if !self.is_opening(id, runtime) {
            return Ok(());
        }
        let desktop = Arc::new(desktop);
        let cursor = desktop.cursor();
        let focused = desktop
            .frames()
            .iter()
            .position(|frame| crate::overlay::contains(frame.monitor().bounds, cursor))
            .unwrap_or(0);
        let mut indices: Vec<_> = (0..desktop.frames().len()).collect();
        if indices.is_empty() {
            return Err(NianovaError::Platform("没有可用的截图显示器".into()));
        }
        indices.swap(0, focused);
        // Resolve every destination before showing the first window.
        let displays = cx.update(|cx| {
            indices
                .iter()
                .map(|&index| {
                    let monitor = desktop.frames()[index].monitor();
                    context
                        .window_actions
                        .capture_display_id(monitor, cx)
                        .ok_or_else(|| {
                            NianovaError::Platform("显示器配置已更改，请重试截图".into())
                        })
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let frame_desktop = Arc::clone(&desktop);
        let first = cx
            .background_executor()
            .spawn(async move {
                let frame = &frame_desktop.frames()[focused];
                display_images(frame.monitor().bounds, frame.rgba())
            })
            .await?;
        tracing::debug!(
            request = id,
            elapsed_ms = elapsed(),
            focused = true,
            "capture preview prepared"
        );
        if !self.is_opening(id, runtime) {
            return Ok(());
        }
        let secondary = &indices[1..];
        let frame_desktop = Arc::clone(&desktop);
        let secondary_images = (!secondary.is_empty()).then(|| {
            let secondary = secondary.to_vec();
            cx.background_executor().spawn(async move {
                secondary
                    .par_iter()
                    .map(|&index| {
                        let frame = &frame_desktop.frames()[index];
                        display_images(frame.monitor().bounds, frame.rgba())
                    })
                    .collect::<Result<Vec<_>>>()
            })
        });
        let session = Arc::new(OverlaySession::new(
            id,
            desktop,
            Arc::clone(runtime),
            context.clone(),
        ));
        self.state.lock().session = Some(Arc::clone(&session));
        let mut first = Some(first);
        let mut secondary_images = secondary_images;
        let mut prepared = Vec::new().into_iter();
        for (position, (index, display)) in indices.into_iter().zip(displays).enumerate() {
            if !self.is_opening(id, runtime) {
                self.remove_session(id, cx);
                return Ok(());
            }
            let view_owner = Arc::clone(self);
            let view_session = Arc::clone(&session);
            let focus = position == 0;
            let monitor = session.desktop.frames()[index].monitor();
            let images = if focus {
                first.take().expect("cursor display preview")
            } else {
                if let Some(task) = secondary_images.take() {
                    prepared = task.await?.into_iter();
                    tracing::debug!(
                        request = id,
                        elapsed_ms = elapsed(),
                        focused = false,
                        "capture previews prepared"
                    );
                    if !self.is_opening(id, runtime) {
                        return Ok(());
                    }
                }
                prepared.next().expect("secondary display preview")
            };
            let opened = cx
                .update(|cx| {
                    let window_actions = Arc::clone(&context.window_actions);
                    open_window(window_options(monitor, display), cx, move |window, cx| {
                        window_actions.apply_window_corner_preference(
                            window,
                            WindowCornerPreference::DoNotRound,
                            cx,
                        );
                        cx.new(|cx| {
                            OverlayView::new(view_owner, view_session, monitor, images, window, cx)
                        })
                    })
                })
                .await;
            let (handle, view) =
                opened.map_err(|err| NianovaError::Platform(format!("无法打开截图遮罩：{err}")))?;
            tracing::debug!(
                request = id,
                elapsed_ms = elapsed(),
                focused = focus,
                "capture overlay window created"
            );
            if !self.is_opening(id, runtime) {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                self.remove_session(id, cx);
                return Ok(());
            }
            self.state.lock().windows.push(handle);
            cx.update(|cx| {
                context
                    .window_actions
                    .show_capture_surface(handle, monitor, focus, cx)
            })
            .await?;
            if !self.is_opening(id, runtime) {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                return Ok(());
            }
            cx.update(|cx| {
                handle.update(cx, |_, _, cx| {
                    view.update(cx, |view, cx| view.surface_shown(start, focus, cx));
                })
            })
            .map_err(|_| NianovaError::Platform("截图遮罩在显示时已关闭".into()))?;
        }
        cx.update(|cx| self.refresh_overlays(cx));
        Ok(())
    }

    fn remove_session(&self, id: u64, cx: &mut AsyncApp) {
        cx.update(|cx| self.close_overlay(Some(id), cx));
    }

    pub(crate) fn close_overlay(&self, request: Option<u64>, cx: &mut App) {
        let mut state = self.state.lock();
        if let Some(request) = request
            && state.lifetime.pending != Some(request)
            && !state
                .session
                .as_ref()
                .is_some_and(|session| session.id == request)
        {
            return;
        }
        state.lifetime.cancel();
        let session = state.session.take();
        let starting_scroll = state.starting_scroll.take();
        let handles = std::mem::take(&mut state.windows);
        drop(state);
        if let Some(capture) = starting_scroll {
            self.close_long_capture(Some(&capture), cx);
        }
        if let Some(session) = session {
            session.clear_preview(cx);
        }
        cx.defer(move |cx| {
            for handle in handles {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
        self.release_fonts_if_idle();
    }

    /// Frees cached fonts when neither an overlay session nor a background render uses them.
    pub(crate) fn release_fonts_if_idle(&self) {
        let idle = {
            let state = self.state.lock();
            state.session.is_none() && state.active_renders == 0
        };
        if idle {
            crate::compose::release_font_cache();
        }
    }

    pub(crate) fn refresh_overlays(&self, cx: &mut App) {
        let handles = self.state.lock().windows.clone();
        let mut leased = Vec::new();
        for handle in handles {
            if handle.update(cx, |_, window, _| window.refresh()).is_err() {
                leased.push(handle);
            }
        }
        if !leased.is_empty() {
            cx.defer(move |cx| {
                for handle in leased {
                    let _ = handle.update(cx, |_, window, _| window.refresh());
                }
            });
        }
    }

    pub(crate) fn refresh_other_overlays(&self, skip: AnyWindowHandle, cx: &mut App) {
        let handles = self.state.lock().windows.clone();
        let mut leased = Vec::new();
        for handle in handles {
            if handle == skip {
                continue;
            }
            if handle.update(cx, |_, window, _| window.refresh()).is_err() {
                leased.push(handle);
            }
        }
        if !leased.is_empty() {
            cx.defer(move |cx| {
                for handle in leased {
                    let _ = handle.update(cx, |_, window, _| window.refresh());
                }
            });
        }
    }

    pub fn begin_selection_export(&self) -> Option<SelectionExport> {
        let mut state = self.state.lock();
        let session = state.session.as_ref()?.clone();
        if !session.runtime.is_active() {
            return None;
        }
        state.next_export += 1;
        let request_id = state.next_export;
        let editor = session.edit.lock().begin_export(request_id)?;
        Some(SelectionExport {
            request_id,
            desktop: Arc::clone(&session.desktop),
            editor,
        })
    }

    pub fn is_current_selection_export(&self, request_id: u64) -> bool {
        self.state.lock().session.as_ref().is_some_and(|session| {
            session.runtime.is_active() && session.edit.lock().is_current_export(request_id)
        })
    }

    pub fn complete_selection_export(&self, request_id: u64, outcome: Result<bool>, cx: &mut App) {
        let Some(session) = self.state.lock().session.clone() else {
            return;
        };
        if !session.runtime.is_active() {
            return;
        }
        let result = session.edit.lock().finish_export(request_id, outcome);
        match result {
            ExportResult::Stale => {}
            ExportResult::Close => self.close_overlay(Some(session.id), cx),
            ExportResult::KeepOpen => self.refresh_overlays(cx),
        }
    }

    fn close_pins(&self, cx: &mut App) {
        let handles: Vec<_> = self.pins.lock().close_all().collect();
        cx.defer(move |cx| {
            for handle in handles {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
        self.release_fonts_if_idle();
    }

    pub(crate) fn forget_pin(&self, id: u64) {
        self.pins.lock().remove(id);
    }

    pub(crate) fn forget_ocr_window(&self, request: u64) {
        self.ocr_windows.lock().remove(request);
    }

    pub(crate) fn close_ocr_windows(&self, cx: &mut App) {
        let handles: Vec<_> = self.ocr_windows.lock().close_all().collect();
        cx.defer(move |cx| {
            for handle in handles {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
    }

    async fn show_prepared_pin(
        self: &Arc<Self>,
        prepared: PreparedPin,
        anchor: Option<PinAnchor>,
        runtime: Arc<CaptureRuntime>,
        context: &WindowSlotContext,
        request: u64,
        cx: &mut AsyncApp,
    ) -> Result<bool> {
        if !runtime.is_active() || !self.pins.lock().is_pending(request) {
            return Ok(false);
        }
        let owner = Arc::clone(self);
        let pin_runtime = Arc::clone(&runtime);
        let handle = cx
            .update(|cx| open_pin(prepared, anchor, context, owner, pin_runtime, request, cx))
            .await?;
        if runtime.is_active() && self.pins.lock().open(request, handle) {
            return Ok(true);
        }
        let _ = handle.update(cx, |_, window, _| window.remove_window());
        Ok(false)
    }

    fn pin_image(
        self: &Arc<Self>,
        path: PathBuf,
        context: &WindowSlotContext,
        cx: &mut App,
    ) -> Result<()> {
        let runtime = self
            .service
            .runtime()
            .filter(|runtime| runtime.is_active())
            .ok_or_else(|| NianovaError::PermissionDenied("截图插件尚未启用".into()))?;
        let request = self.pins.lock().start();
        let owner = Arc::clone(self);
        let context = context.clone();
        let reader = Arc::clone(&runtime.file_reader);
        let task = cx.background_executor().spawn(async move {
            let image = load_image_png(reader.as_ref(), &path)?;
            PreparedPin::new(image)
        });
        cx.spawn(async move |cx| {
            let result = match task.await {
                Ok(pin) => {
                    owner
                        .show_prepared_pin(pin, None, Arc::clone(&runtime), &context, request, cx)
                        .await
                }
                Err(error) => Err(error),
            };
            if !matches!(result, Ok(true)) {
                if let Err(error) = result
                    && runtime.is_active()
                    && owner.pins.lock().is_pending(request)
                {
                    runtime.notifier.notify(&format!("贴图失败：{error}"));
                }
                owner.forget_pin(request);
            }
        })
        .detach();
        Ok(())
    }

    pub(crate) fn pin_selection(self: &Arc<Self>, cx: &mut App) {
        let Some(snapshot) = self.begin_selection_export() else {
            return;
        };
        let guard = FontRenderGuard::new(self);
        let Some(session) = self.state.lock().session.clone() else {
            return;
        };
        self.refresh_overlays(cx);
        let selection = snapshot.editor.selection();
        let toolbar_monitor = session.edit.lock().toolbar_monitor;
        let anchor = session
            .desktop
            .frames()
            .iter()
            .find(|frame| frame.monitor().id == toolbar_monitor)
            .map(|frame| PinAnchor {
                selection,
                monitor: frame.monitor(),
            });
        let runtime = Arc::clone(&session.runtime);
        let context = session.context.clone();
        let owner = Arc::clone(self);
        let export_id = snapshot.request_id;
        let pin_request = self.pins.lock().start();
        cx.spawn(async move |cx| {
            let _guard = guard;
            let result = cx
                .background_executor()
                .spawn(async move {
                    let image = compose_png(&snapshot.desktop, &snapshot.editor)?;
                    PreparedPin::new(image)
                })
                .await;
            let outcome = if owner.is_current_selection_export(export_id) {
                match result {
                    Ok(pin) => {
                        owner
                            .show_prepared_pin(
                                pin,
                                anchor,
                                Arc::clone(&runtime),
                                &context,
                                pin_request,
                                cx,
                            )
                            .await
                    }
                    Err(error) => Err(error),
                }
            } else {
                Ok(false)
            };
            if matches!(outcome, Ok(true)) && !owner.is_current_selection_export(export_id) {
                let handle = owner.pins.lock().windows.remove(&pin_request);
                if let Some(handle) = handle {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            } else if !matches!(outcome, Ok(true)) {
                owner.forget_pin(pin_request);
            }
            cx.update(|cx| owner.complete_selection_export(export_id, outcome, cx));
        })
        .detach();
    }

    pub(crate) fn ocr_selection(self: &Arc<Self>, cx: &mut App) {
        let Some(snapshot) = self.begin_selection_export() else {
            return;
        };
        let Some(session) = self.state.lock().session.clone() else {
            return;
        };
        let selection = snapshot.editor.selection();
        let runtime = Arc::clone(&session.runtime);
        let service = Arc::clone(&self.service);
        let anchor = ocr_selection_anchor(&session, selection, cx);
        let owner = Arc::clone(self);
        let export_id = snapshot.request_id;
        let request = self.ocr_windows.lock().start();
        cx.spawn(async move |cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crop_for_ocr(&snapshot.desktop, &snapshot.editor) })
                .await;
            if !owner.is_current_selection_export(export_id) || !runtime.is_active() {
                owner.forget_ocr_window(request);
                cx.update(|cx| owner.complete_selection_export(export_id, Ok(false), cx));
                return;
            }
            match result {
                Ok(image) => {
                    cx.update(|cx| owner.complete_selection_export(export_id, Ok(true), cx));
                    owner
                        .present_ocr_image(image, anchor, runtime, service, request, cx)
                        .await;
                }
                Err(error) => {
                    owner.forget_ocr_window(request);
                    let message = format!("OCR 图像裁剪失败：{error}");
                    runtime.notifier.notify(&message);
                    cx.update(|cx| {
                        owner.complete_selection_export(
                            export_id,
                            Err(NianovaError::InvalidInput(message)),
                            cx,
                        )
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn ocr_pin_image(
        self: &Arc<Self>,
        image: crate::CaptureImage,
        window: &Window,
        cx: &mut App,
    ) {
        let Some(runtime) = self.service.runtime().filter(|runtime| runtime.is_active()) else {
            return;
        };
        let wb = window.bounds();
        let origin = point(wb.left(), wb.bottom() + px(8.0));
        let display_id = window.display(cx).map(|display| display.id());
        let anchor = Some(OcrWindowAnchor { origin, display_id });
        let request = self.ocr_windows.lock().start();
        let owner = Arc::clone(self);
        let service = Arc::clone(&self.service);
        cx.spawn(async move |cx| {
            let result = cx
                .background_executor()
                .spawn(async move { decode_png_for_ocr(&image) })
                .await;
            match result {
                Ok(ocr_image) => {
                    owner
                        .present_ocr_image(ocr_image, anchor, runtime, service, request, cx)
                        .await;
                }
                Err(error) => {
                    owner.forget_ocr_window(request);
                    if runtime.is_active() {
                        runtime
                            .notifier
                            .notify(&format!("OCR 图像解码失败：{error}"));
                    }
                }
            }
        })
        .detach();
    }

    async fn present_ocr_image(
        self: &Arc<Self>,
        image: nianova_ext_sdk::OcrImage,
        anchor: Option<OcrWindowAnchor>,
        runtime: Arc<CaptureRuntime>,
        service: Arc<CaptureService>,
        request: u64,
        cx: &mut AsyncApp,
    ) {
        if !runtime.is_active() {
            self.forget_ocr_window(request);
            return;
        }
        let owner = Arc::clone(self);
        let rt_for_open = Arc::clone(&runtime);
        let task = cx.update(move |cx| {
            open_ocr_window(image, anchor, owner, rt_for_open, service, request, cx)
        });
        match task.await {
            Ok(handle) => {
                if runtime.is_active() && self.ocr_windows.lock().open(request, handle) {
                    return;
                }
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                self.forget_ocr_window(request);
            }
            Err(error) => {
                self.forget_ocr_window(request);
                if runtime.is_active() {
                    runtime
                        .notifier
                        .notify(&format!("文字识别窗口打开失败：{error}"));
                }
            }
        }
    }

    pub(crate) fn export(self: &Arc<Self>, destination: ExportDestination, cx: &mut App) {
        let Some(snapshot) = self.begin_selection_export() else {
            return;
        };
        let guard = FontRenderGuard::new(self);
        let Some(session) = self.state.lock().session.clone() else {
            return;
        };
        let runtime = Arc::clone(&session.runtime);
        let owner = Arc::clone(self);
        let id = snapshot.request_id;
        self.refresh_overlays(cx);
        cx.spawn(async move |cx| {
            let _guard = guard;
            let image = cx
                .background_executor()
                .spawn(async move { compose_png(&snapshot.desktop, &snapshot.editor) })
                .await;
            if !owner.is_current_selection_export(id) {
                return;
            }
            let result = match (destination, image) {
                (_, Err(error)) => Err(error),
                (ExportDestination::Save, Ok(image)) => {
                    let exporter = Arc::new(SelectionFileExporter {
                        owner: Arc::clone(&owner),
                        request: id,
                        writer: Arc::clone(&runtime.file_exporter),
                    });
                    cx.update(|cx| prompt_save_png(exporter, image.png_bytes, cx))
                        .await
                }
                (ExportDestination::Clipboard, Ok(image)) => {
                    let exporter = Arc::clone(&owner);
                    cx.background_executor()
                        .spawn(async move {
                            if !exporter.is_current_selection_export(id) {
                                return Ok(false);
                            }
                            runtime
                                .clipboard
                                .write_payload(&ClipboardPayload::ImagePng {
                                    png_bytes: image.png_bytes.as_ref().to_vec(),
                                    width: image.width,
                                    height: image.height,
                                })
                                .map(|_| true)
                        })
                        .await
                }
            };
            cx.update(|cx| owner.complete_selection_export(id, result, cx));
        })
        .detach();
    }
}

/// Capture command registered in the host's generic standalone window slot.
pub struct CaptureWindowFactory {
    pub(crate) command_id: &'static str,
    pub(crate) windows: Arc<CaptureWindows>,
}

impl CaptureWindowFactory {
    pub fn new(command_id: &'static str, windows: Arc<CaptureWindows>) -> Self {
        Self {
            command_id,
            windows,
        }
    }
}

impl WindowSlotFactory for CaptureWindowFactory {
    fn command_id(&self) -> &str {
        self.command_id
    }
    fn extension_id(&self) -> &str {
        EXT_CAPTURE_ID
    }
    fn open(&self, _payload: Option<&str>, _cx: &mut App) -> Result<()> {
        Err(NianovaError::InvalidInput("截图需要宿主窗口上下文".into()))
    }
    fn open_with_context(
        &self,
        payload: Option<&str>,
        context: &WindowSlotContext,
        cx: &mut App,
    ) -> Result<()> {
        match self.command_id {
            CMD_CAPTURE_START => self.windows.start(context, cx),
            CMD_CAPTURE_PIN => {
                self.windows.pin_selection(cx);
                Ok(())
            }
            CMD_CAPTURE_PIN_IMAGE => {
                let path = payload
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| NianovaError::InvalidInput("贴图需要图片文件路径".into()))?;
                self.windows.pin_image(PathBuf::from(path), context, cx)
            }
            _ => Err(NianovaError::InvalidInput("无法识别截图命令".into())),
        }
    }
    fn requires_payload(&self) -> bool {
        self.command_id == CMD_CAPTURE_PIN_IMAGE
    }
    fn close_window(&self, cx: &mut App) {
        match self.command_id {
            CMD_CAPTURE_START => {
                self.windows.close_long_capture(None, cx);
                self.windows.close_overlay(None, cx);
            }
            CMD_CAPTURE_PIN | CMD_CAPTURE_PIN_IMAGE => self.windows.close_pins(cx),
            _ => {}
        }
        self.windows.close_ocr_windows(cx);
        self.windows.release_fonts_if_idle();
    }
}

/// Plugin-owned settings panel for `official.capture`.
pub struct CaptureSettingsPanel {
    service: Arc<CaptureService>,
}

impl CaptureSettingsPanel {
    pub fn new(service: Arc<CaptureService>) -> Self {
        Self { service }
    }
}

struct OcrSettingsMonitor {
    runtime: Weak<CaptureRuntime>,
    dirty: Arc<AtomicBool>,
    last_render: Instant,
    _subscription: Option<OcrStatusSubscription>,
    running: bool,
}

static OCR_SETTINGS_MONITOR: OnceLock<Mutex<Option<OcrSettingsMonitor>>> = OnceLock::new();

fn ensure_ocr_settings_monitor(runtime: &Arc<CaptureRuntime>, cx: &mut App) {
    let slot = OCR_SETTINGS_MONITOR.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock();
    let same_runtime = guard
        .as_ref()
        .and_then(|m| m.runtime.upgrade())
        .is_some_and(|current| Arc::ptr_eq(&current, runtime));
    if same_runtime {
        if let Some(m) = guard.as_mut() {
            m.last_render = Instant::now();
        }
    } else {
        let dirty = Arc::new(AtomicBool::new(false));
        let subscription = runtime
            .ocr
            .subscribe_status({
                let dirty = Arc::clone(&dirty);
                Arc::new(move || {
                    dirty.store(true, Ordering::SeqCst);
                })
            })
            .ok();
        *guard = Some(OcrSettingsMonitor {
            runtime: Arc::downgrade(runtime),
            dirty,
            last_render: Instant::now(),
            _subscription: subscription,
            running: false,
        });
    }
    let should_spawn = guard.as_ref().is_some_and(|m| !m.running);
    if !should_spawn {
        return;
    }
    if let Some(m) = guard.as_mut() {
        m.running = true;
    }
    drop(guard);

    cx.spawn(async move |cx| {
        let mut last_dirty = Instant::now();
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let outcome = {
                let Some(slot) = OCR_SETTINGS_MONITOR.get() else {
                    break;
                };
                let mut guard = slot.lock();
                let Some(m) = guard.as_mut() else {
                    break;
                };
                let runtime = m.runtime.upgrade();
                if !runtime.as_ref().is_some_and(|rt| rt.is_active()) {
                    m.running = false;
                    (false, true)
                } else {
                    let dirty_now = m.dirty.swap(false, Ordering::SeqCst);
                    if dirty_now {
                        last_dirty = Instant::now();
                    }
                    let idle_expired = m.last_render.elapsed() >= Duration::from_secs(15)
                        && last_dirty.elapsed() >= Duration::from_secs(15);
                    if idle_expired {
                        m.running = false;
                        (false, true)
                    } else {
                        (dirty_now, false)
                    }
                }
            };
            if outcome.0 {
                cx.update(|cx| cx.refresh_windows());
            }
            if outcome.1 {
                break;
            }
        }
    })
    .detach();
}

fn save_ocr_setting(ctx: &ExtensionUiContext, key: &str, value: serde_json::Value, cx: &mut App) {
    if let Err(err) = ctx.storage.set_setting_json(key, value) {
        if let Some(notifier) = &ctx.notifier {
            notifier.notify(&format!("保存 OCR 设置失败：{err}"));
        }
        return;
    }
    ctx.notify_settings_changed(cx);
    cx.refresh_windows();
}

fn run_settings_model_action(
    runtime: Arc<CaptureRuntime>,
    ctx: ExtensionUiContext,
    action: ModelAction,
    engine_id: String,
    cx: &mut App,
) {
    let ocr = Arc::clone(&runtime.ocr);
    let task = cx.background_executor().spawn(async move {
        match action {
            ModelAction::Download => ocr.start_model_download(&engine_id),
            ModelAction::Cancel => ocr.cancel_model_download(&engine_id),
            ModelAction::Delete => ocr.delete_model(&engine_id),
        }
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            if let Err(err) = result
                && let Some(notifier) = &ctx.notifier
            {
                notifier.notify(&format!("OCR 模型操作失败：{err}"));
            }
            cx.refresh_windows();
        });
    })
    .detach();
    cx.refresh_windows();
}

fn read_setting_string(ctx: &ExtensionUiContext, key: &str, fallback: &str) -> String {
    ctx.storage
        .get_setting_json(key)
        .ok()
        .flatten()
        .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

pub(crate) fn dropdown_select_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    accessibility_label: impl Into<SharedString>,
    width: f32,
    build: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let tokens = design_tokens(cx);
    let label = label.into();
    Button::new(id)
        .outline()
        .rounded(ButtonRounded::Size(px(tokens.button_radius)))
        .h(px(32.0))
        .w(px(width))
        .min_w(px(width))
        .accessibility_label(accessibility_label)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(div().flex_1().min_w_0().truncate().text_sm().child(label))
                .child(
                    Icon::new(IconName::ChevronDown)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                ),
        )
        .dropdown_menu_with_anchor(gpui_kit::Anchor::BottomLeft, build)
        .into_any_element()
}

fn render_ocr_settings(
    service: &Arc<CaptureService>,
    ctx: &ExtensionUiContext,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let fg = theme.foreground;
    let muted = theme.muted_foreground;
    let hint_bg = theme.secondary;
    let hint_border = theme.border;

    let mut section = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .child(section_header("文字识别 (OCR)", cx));

    let Some(runtime) = service.runtime().filter(|runtime| runtime.is_active()) else {
        return section
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("文字识别服务当前未启用，请启用截图插件后管理 OCR 引擎与模型。"),
            )
            .into_any_element();
    };
    ensure_ocr_settings_monitor(&runtime, cx);

    let default_engine = read_setting_string(ctx, SETTING_OCR_ENGINE_KEY, OCR_ENGINE_SYSTEM);
    let default_language = read_setting_string(ctx, SETTING_OCR_LANGUAGE_KEY, OCR_LANGUAGE_AUTO);
    let auto_copy = ctx
        .storage
        .get_setting_json(SETTING_OCR_AUTO_COPY_KEY)
        .ok()
        .flatten()
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    let engines = runtime.ocr.list_engines();

    let engine_control: AnyElement = if engines.is_empty() {
        div()
            .text_xs()
            .text_color(muted)
            .child("暂无可用 OCR 引擎")
            .into_any_element()
    } else {
        let selected_label = engines
            .iter()
            .find(|engine| engine.id == default_engine)
            .map(|engine| engine.display_name.clone())
            .unwrap_or_else(|| default_engine.clone());
        let options = engines.clone();
        let engine_menu_ctx = ctx.clone();
        let default_engine_for_menu = default_engine.clone();
        dropdown_select_button(
            "capture-ocr-engine-select",
            selected_label,
            "选择默认识别引擎",
            220.0,
            move |menu, _, _| {
                let mut menu = menu.min_w(px(240.0)).max_h(px(320.0));
                for engine in &options {
                    let selected = engine.id == default_engine_for_menu;
                    let item_label = match &engine.status {
                        OcrEngineStatus::Ready => engine.display_name.clone(),
                        OcrEngineStatus::MissingModel { .. } => {
                            format!("{}（未下载）", engine.display_name)
                        }
                        _ => format!(
                            "{}（{}）",
                            engine.display_name,
                            ocr_engine_status_label(&engine.status)
                        ),
                    };
                    let id = engine.id.clone();
                    let item_ctx = engine_menu_ctx.clone();
                    menu = menu.item(PopupMenuItem::new(item_label).checked(selected).on_click(
                        move |_, _, cx| {
                            save_ocr_setting(
                                &item_ctx,
                                SETTING_OCR_ENGINE_KEY,
                                serde_json::json!(id),
                                cx,
                            );
                        },
                    ));
                }
                menu
            },
            cx,
        )
        .into_any_element()
    };
    section = section.child(setting_row(
        "capture-setting-ocr-engine",
        "默认识别引擎",
        Some(SharedString::from("截图与贴图触发文字识别时默认使用的引擎")),
        engine_control,
        cx,
    ));

    let is_system_engine = default_engine == OCR_ENGINE_SYSTEM;
    let (language_description, language_control): (SharedString, AnyElement) = if is_system_engine {
        let system_languages = engines
            .iter()
            .find(|engine| engine.id == OCR_ENGINE_SYSTEM)
            .map(|engine| engine.languages.clone())
            .unwrap_or_default();
        let control: AnyElement = if system_languages.is_empty() {
            div()
                .text_xs()
                .text_color(muted)
                .child("无可用语言（请在 Windows 设置中安装 OCR 语言包）")
                .into_any_element()
        } else {
            let selected_label = system_languages
                .iter()
                .find(|lang| lang.tag == default_language)
                .or_else(|| system_languages.first())
                .map(|lang| lang.display_name.clone())
                .unwrap_or_else(|| "自动（跟随系统）".to_owned());
            let lang_menu_ctx = ctx.clone();
            dropdown_select_button(
                "capture-ocr-language-select",
                selected_label,
                "选择系统 OCR 识别语言",
                220.0,
                move |menu, _, _| {
                    let mut menu = menu.min_w(px(240.0)).max_h(px(320.0));
                    for lang in &system_languages {
                        let tag = lang.tag.clone();
                        let selected = lang.tag == default_language;
                        let item_ctx = lang_menu_ctx.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.display_name.clone())
                                .checked(selected)
                                .on_click(move |_, _, cx| {
                                    save_ocr_setting(
                                        &item_ctx,
                                        SETTING_OCR_LANGUAGE_KEY,
                                        serde_json::json!(tag),
                                        cx,
                                    );
                                }),
                        );
                    }
                    menu
                },
                cx,
            )
            .into_any_element()
        };
        (
            SharedString::from("用于 Windows 系统原生 OCR（仅列出已安装的中文与英文语言包）"),
            control,
        )
    } else {
        let model_lang_label = engines
            .iter()
            .find(|engine| engine.id == default_engine)
            .and_then(|engine| engine.languages.first())
            .map(|lang| lang.display_name.as_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("自动（中文 / 英文）");
        let control: AnyElement = div()
            .id("capture-ocr-model-lang-badge")
            .flex()
            .items_center()
            .child(status_badge(model_lang_label, cx))
            .into_any_element();
        (
            SharedString::from("离线模型原生同时支持中文与英文，无需手动切换语言包"),
            control,
        )
    };
    section = section.child(setting_row(
        "capture-setting-ocr-language",
        "识别语言",
        Some(language_description),
        language_control,
        cx,
    ));

    if is_system_engine {
        let system_languages = engines
            .iter()
            .find(|engine| engine.id == OCR_ENGINE_SYSTEM)
            .map(|engine| engine.languages.as_slice())
            .unwrap_or(&[]);
        let has_zh = system_languages.iter().any(|lang| {
            lang.tag
                .get(..2)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("zh"))
        });
        let has_en = system_languages.iter().any(|lang| {
            lang.tag
                .get(..2)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("en"))
        });
        let missing_hint = match (has_zh, has_en) {
            (true, false) => Some(
                "当前 Windows 未安装英文 OCR 语言包，可在 Windows 设置 → 时间和语言 → 语言和区域添加英语语言包，或切换下方离线模型（原生支持中文与英文）",
            ),
            (false, true) => Some(
                "当前 Windows 未安装中文 OCR 语言包，可在 Windows 设置 → 时间和语言 → 语言和区域添加中文语言包，或切换下方离线模型（原生支持中文与英文）",
            ),
            (false, false) if !system_languages.is_empty() => Some(
                "当前 Windows 未安装中文或英文 OCR 语言包，可在 Windows 设置 → 时间和语言 → 语言和区域添加中文或英语语言包，或切换下方离线模型（原生支持中文与英文）",
            ),
            _ => None,
        };
        if let Some(hint) = missing_hint {
            let tokens = design_tokens(cx);
            section = section.child(
                div()
                    .id("capture-ocr-lang-pack-hint")
                    .px_3()
                    .py_2p5()
                    .rounded(px(tokens.chip_radius.min(8.0)))
                    .bg(hint_bg)
                    .border_1()
                    .border_color(hint_border)
                    .text_xs()
                    .text_color(fg)
                    .child(hint),
            );
        }
    }

    let ctx_auto_copy = ctx.clone();
    let auto_copy_switch = Switch::new("capture-ocr-auto-copy-switch")
        .accessibility_label("识别后自动复制全文")
        .checked(auto_copy)
        .on_change(move |checked: &bool, _, cx| {
            save_ocr_setting(
                &ctx_auto_copy,
                SETTING_OCR_AUTO_COPY_KEY,
                serde_json::json!(*checked),
                cx,
            );
        });
    section = section.child(setting_row(
        "capture-setting-ocr-auto-copy",
        "识别后自动复制全文",
        Some(SharedString::from("识别成功且文本非空时自动写入系统剪贴板")),
        auto_copy_switch,
        cx,
    ));

    let local_models: Vec<_> = engines
        .iter()
        .filter(|engine| engine.requires_model)
        .collect();
    let mut card_body = div().w_full().flex().flex_col().gap_3().child(
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_medium()
                    .text_color(fg)
                    .child("离线高精度模型"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("按需下载 · 多模型共享推理运行时"),
            ),
    );

    if local_models.is_empty() {
        card_body = card_body.child(
            div()
                .text_xs()
                .text_color(muted)
                .child("当前暂无本地离线模型。"),
        );
    } else {
        for (index, engine) in local_models.iter().enumerate() {
            if index > 0 {
                card_body = card_body.child(separator());
            }
            let badge: AnyElement = match &engine.status {
                OcrEngineStatus::Ready => status_badge(
                    format!(
                        "已安装 · {} MB",
                        format_mb(engine.installed_bytes.unwrap_or(0))
                    ),
                    cx,
                )
                .into_any_element(),
                OcrEngineStatus::MissingModel { required_bytes } => div()
                    .text_xs()
                    .text_color(muted)
                    .child(format!("约 {} MB", format_mb(*required_bytes)))
                    .into_any_element(),
                OcrEngineStatus::Downloading {
                    downloaded_bytes,
                    total_bytes,
                } => {
                    let percent = download_progress_percent(*downloaded_bytes, *total_bytes);
                    status_badge(format!("下载中 {percent}%"), cx).into_any_element()
                }
                OcrEngineStatus::Unavailable { .. } => div()
                    .text_xs()
                    .text_color(muted)
                    .child("不可用")
                    .into_any_element(),
            };

            let action_button: Option<Button> = match &engine.status {
                OcrEngineStatus::MissingModel { .. } => Some(tonal_button(
                    ("capture-ocr-model-action", index),
                    "下载",
                    cx,
                )),
                OcrEngineStatus::Downloading { .. } => Some(secondary_button(
                    ("capture-ocr-model-action", index),
                    "取消",
                    cx,
                )),
                OcrEngineStatus::Ready => Some(ghost_button(
                    ("capture-ocr-model-action", index),
                    "删除",
                    cx,
                )),
                OcrEngineStatus::Unavailable { .. } => None,
            };
            let action = match &engine.status {
                OcrEngineStatus::MissingModel { .. } => ModelAction::Download,
                OcrEngineStatus::Downloading { .. } => ModelAction::Cancel,
                _ => ModelAction::Delete,
            };

            let action_runtime = Arc::clone(&runtime);
            let action_ctx = ctx.clone();
            let engine_id = engine.id.clone();
            let mut item_col = div().w_full().flex().flex_col().gap_2().child(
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
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_medium()
                                            .text_color(fg)
                                            .child(engine.display_name.clone()),
                                    )
                                    .child(badge),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .truncate()
                                    .child(engine.description.clone()),
                            ),
                    )
                    .when_some(action_button, |row, button| {
                        row.child(button.small().on_click(move |_, _, cx| {
                            run_settings_model_action(
                                Arc::clone(&action_runtime),
                                action_ctx.clone(),
                                action,
                                engine_id.clone(),
                                cx,
                            );
                        }))
                    }),
            );
            if let OcrEngineStatus::Downloading {
                downloaded_bytes,
                total_bytes,
            } = &engine.status
            {
                let percent = download_progress_percent(*downloaded_bytes, *total_bytes);
                item_col = item_col.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(progress_bar(("capture-ocr-dl-bar", index), percent as f32).w_full())
                        .child(div().text_xs().text_color(muted).child(format!(
                            "{} MB / {} MB ({percent}%)",
                            format_mb(*downloaded_bytes),
                            format_mb(*total_bytes)
                        ))),
                );
            }
            card_body = card_body.child(item_col);
        }
    }

    section
        .child(
            outlined_card(cx)
                .id("capture-ocr-models-card")
                .child(card_body),
        )
        .into_any_element()
}

impl SettingsPanelFactory for CaptureSettingsPanel {
    fn extension_id(&self) -> &str {
        EXT_CAPTURE_ID
    }

    fn render_panel(
        &self,
        ctx: &ExtensionUiContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let hide_own_windows = ctx
            .storage
            .get_setting_json(SETTING_HIDE_OWN_WINDOWS_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);

        let ctx_toggle = ctx.clone();
        let control = Switch::new("capture-hide-own-windows-switch")
            .accessibility_label("截图时隐藏 Nianova 窗口")
            .checked(hide_own_windows)
            .on_change(move |checked: &bool, _, cx| {
                if let Err(err) = ctx_toggle
                    .storage
                    .set_setting_json(SETTING_HIDE_OWN_WINDOWS_KEY, serde_json::json!(*checked))
                {
                    if let Some(notifier) = &ctx_toggle.notifier {
                        notifier.notify(&format!("保存截图设置失败：{err}"));
                    }
                    return;
                }
                ctx_toggle.notify_settings_changed(cx);
                cx.refresh_windows();
            });

        let long_capture_mode = ctx
            .storage
            .get_setting_json(SETTING_LONG_CAPTURE_MODE_KEY)
            .ok()
            .flatten()
            .and_then(|value| value.as_str().map(LongCaptureMode::from_setting_str))
            .unwrap_or_default();
        let automatic_label = "自动滚动";
        let manual_label = "手动滚动";
        let selected_label = match long_capture_mode {
            LongCaptureMode::Automatic => automatic_label,
            LongCaptureMode::Manual => manual_label,
        };
        let mode_menu_ctx = ctx.clone();
        let mode_control = dropdown_select_button(
            "capture-long-capture-mode-select",
            selected_label,
            "长截图默认滚动方式",
            140.0,
            move |mut menu, _, _| {
                for (mode, label) in [
                    (LongCaptureMode::Automatic, automatic_label),
                    (LongCaptureMode::Manual, manual_label),
                ] {
                    let item_ctx = mode_menu_ctx.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(mode == long_capture_mode)
                            .on_click(move |_, _, cx| {
                                if let Err(err) = item_ctx.storage.set_setting_json(
                                    SETTING_LONG_CAPTURE_MODE_KEY,
                                    serde_json::json!(mode.as_setting_str()),
                                ) {
                                    if let Some(notifier) = &item_ctx.notifier {
                                        notifier.notify(&format!("保存截图设置失败：{err}"));
                                    }
                                    return;
                                }
                                item_ctx.notify_settings_changed(cx);
                                cx.refresh_windows();
                            }),
                    );
                }
                menu
            },
            cx,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(setting_row(
                "capture-setting-hide-own-windows",
                "截图时隐藏 Nianova 窗口",
                Some(SharedString::from(
                    "开启后开始截图时将 Nianova 窗口从截取画面中排除；关闭则直接冻结当前所见画面（可截取 Nianova 界面与贴图）",
                )),
                control,
                cx,
            ))
            .child(setting_row(
                "capture-setting-long-capture-mode",
                "长截图默认滚动方式",
                Some(SharedString::from(
                    "开始长截图时的默认滚动模式；长截图过程中仍可在悬浮控制栏随时切换",
                )),
                mode_control,
                cx,
            ))
            .child(render_ocr_settings(&self.service, ctx, cx))
            .into_any_element()
    }
}

fn ocr_selection_anchor(
    session: &OverlaySession,
    selection: ScreenRect,
    cx: &App,
) -> Option<OcrWindowAnchor> {
    let center_x = i64::from(selection.x) + i64::from(selection.width) / 2;
    let center_y = i64::from(selection.y) + i64::from(selection.height) / 2;
    let monitor = session
        .desktop
        .frames()
        .iter()
        .find(|frame| {
            let b = frame.monitor().bounds;
            center_x >= i64::from(b.x)
                && center_x < i64::from(b.x) + i64::from(b.width)
                && center_y >= i64::from(b.y)
                && center_y < i64::from(b.y) + i64::from(b.height)
        })
        .or_else(|| session.desktop.frames().first())
        .map(|frame| frame.monitor())?;
    let display_id = session
        .context
        .window_actions
        .capture_display_id(monitor, cx);
    let scale = dpi_scale(monitor).max(0.5);
    let origin = match display_id
        .and_then(|id| cx.displays().into_iter().find(|display| display.id() == id))
    {
        Some(display) => {
            let display_origin = display.bounds().origin;
            let rel_x = (i64::from(selection.x) - i64::from(monitor.bounds.x)) as f32 / scale + 8.0;
            let rel_y = (i64::from(selection.y) - i64::from(monitor.bounds.y)
                + i64::from(selection.height)) as f32
                / scale
                + 8.0;
            point(display_origin.x + px(rel_x), display_origin.y + px(rel_y))
        }
        None => point(
            px(selection.x as f32 / scale + 8.0),
            px((i64::from(selection.y) + i64::from(selection.height)) as f32 / scale + 8.0),
        ),
    };
    Some(OcrWindowAnchor { origin, display_id })
}

pub(crate) fn dpi_scale(monitor: ScreenMonitor) -> f32 {
    monitor.dpi as f32 / 96.0
}

pub(crate) fn point_in_desktop(monitor: ScreenMonitor, x: f32, y: f32) -> ScreenPoint {
    let scale = dpi_scale(monitor);
    ScreenPoint {
        x: monitor.bounds.x.saturating_add((x * scale).round() as i32),
        y: monitor.bounds.y.saturating_add((y * scale).round() as i32),
    }
}

fn window_options(monitor: ScreenMonitor, display: DisplayId) -> WindowOptions {
    let scale = dpi_scale(monitor);
    let bounds = monitor.bounds;
    WindowOptions {
        kind: WindowKind::PopUp,
        titlebar: None,
        show: true,
        focus: false,
        display_id: Some(display),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(bounds.x as f32 / scale), px(bounds.y as f32 / scale)),
            size(
                px(bounds.width as f32 / scale),
                px(bounds.height as f32 / scale),
            ),
        ))),
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Opaque,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use nianova_ext_sdk::{
        NianovaError, ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot,
    };

    use super::{ExportResult, RequestLifetime, dpi_scale, point_in_desktop};
    use crate::overlay::OverlayEdit;

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a Windows GPUI graphics session for hidden long-capture controls"]
    fn long_capture_handoff_restores_or_commits_the_same_overlay() {
        use super::*;
        use gpui_kit::{AnyWindowHandle, DisplayId, Task};
        use nianova_ext_sdk::{CapturedRegionFrame, HostRegionCaptureSession, HostScreenCapture};
        use nianova_ui_sdk::{
            CaptureBorder, HostWindowActions, RestoreCaptureWindows, WindowAnchorRect,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        use std::time::{Duration, Instant};

        #[derive(Default)]
        struct Backend {
            deliver: Arc<parking_lot::Mutex<Option<Instant>>>,
            sessions: AtomicUsize,
        }
        struct Session {
            region: ScreenRect,
            deliver: Arc<parking_lot::Mutex<Option<Instant>>>,
        }
        impl HostRegionCaptureSession for Session {
            fn grab_frame(&mut self) -> Result<CapturedRegionFrame> {
                panic!("use region stream")
            }
            fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedRegionFrame>> {
                if let Some(sampled_at) = self.deliver.lock().take() {
                    return Ok(Some(
                        CapturedRegionFrame::new(
                            self.region,
                            vec![255; self.region.checked_capture_pixels()? * 4],
                        )?
                        .with_capture_time(sampled_at),
                    ));
                }
                std::thread::sleep(timeout);
                Ok(None)
            }
        }
        impl HostScreenCapture for Backend {
            fn capture_desktop(&self) -> Result<ScreenSnapshot> {
                panic!("test supplies a frozen desktop")
            }
            fn start_region_session(
                &self,
                _: u64,
                rect: ScreenRect,
            ) -> Result<Box<dyn HostRegionCaptureSession>> {
                self.sessions.fetch_add(1, SeqCst);
                Ok(Box::new(Session {
                    region: rect,
                    deliver: self.deliver.clone(),
                }))
            }
        }

        #[derive(Default)]
        struct Actions {
            fail_control: AtomicBool,
            controls: AtomicUsize,
            borders: AtomicUsize,
            hides: AtomicUsize,
            restores: Arc<AtomicUsize>,
        }
        impl HostWindowActions for Actions {
            fn active_monitor_bounds(&self) -> Option<WindowAnchorRect> {
                None
            }
            fn capture_display_id(&self, _: ScreenMonitor, cx: &App) -> Option<DisplayId> {
                cx.displays().first().map(|display| display.id())
            }
            fn show_long_capture_surface(
                &self,
                _: AnyWindowHandle,
                _: ScreenMonitor,
                selection: Option<ScreenRect>,
                _: &mut App,
            ) -> Task<Result<()>> {
                assert!(selection.is_some());
                self.controls.fetch_add(1, SeqCst);
                Task::ready(if self.fail_control.load(SeqCst) {
                    Err(NianovaError::Platform(
                        "test control placement failure".into(),
                    ))
                } else {
                    Ok(())
                })
            }
            fn show_capture_border(
                &self,
                _: ScreenMonitor,
                _: ScreenRect,
            ) -> Result<Option<CaptureBorder>> {
                self.borders.fetch_add(1, SeqCst);
                Err(NianovaError::Platform("test native border failure".into()))
            }
            fn hide_capture_overlays(
                &self,
                _: Vec<AnyWindowHandle>,
                _: AnyWindowHandle,
                _: &mut App,
            ) -> Task<Result<RestoreCaptureWindows>> {
                self.hides.fetch_add(1, SeqCst);
                let restores = self.restores.clone();
                Task::ready(Ok(Box::new(move |_| {
                    restores.fetch_add(1, SeqCst);
                    Task::ready(())
                })))
            }
        }

        gpui_kit::application()
            .with_quit_mode(gpui_kit::QuitMode::Explicit)
            .run(|cx| {
                gpui_kit::init(cx);
                cx.spawn(async move |cx| {
                    let dir = tempfile::tempdir().unwrap();
                    let backend = Arc::new(Backend::default());
                    let (mut manager, service) =
                        crate::tests::active_capture_with_backend(&dir, backend.clone());
                    let owner = CaptureWindows::new(service.clone());
                    let actions = Arc::new(Actions::default());
                    let desktop = Arc::new(desktop());
                    let monitor = desktop.frames()[0].monitor();
                    let make_overlay = |id| {
                        let storage = manager.ui_storage_for(crate::EXT_CAPTURE_ID).unwrap();
                        Arc::new(OverlaySession::new(
                            id,
                            desktop.clone(),
                            service.runtime().unwrap(),
                            WindowSlotContext::new(
                                ExtensionUiContext::new(
                                    crate::EXT_CAPTURE_ID,
                                    storage,
                                    None,
                                    None,
                                    Arc::new(|_| {}),
                                ),
                                actions.clone(),
                                false,
                            ),
                        ))
                    };
                    let overlay = make_overlay(1);
                    let start = |cx: &mut App, overlay: &Arc<OverlaySession>| {
                        owner.start_long_capture(overlay, monitor, monitor.bounds, cx);
                        let capture = owner.scroll.lock().clone().unwrap();
                        owner.start_long_capture(overlay, monitor, monitor.bounds, cx);
                        assert!(Arc::ptr_eq(owner.scroll.lock().as_ref().unwrap(), &capture));
                        capture
                    };
                    let wait =
                        async |condition: &dyn Fn() -> bool,
                               label: &'static str,
                               executor: gpui_kit::BackgroundExecutor| {
                            let deadline = Instant::now() + Duration::from_secs(6);
                            while !condition() {
                                assert!(Instant::now() < deadline, "{label}");
                                executor.timer(Duration::from_millis(10)).await;
                            }
                        };
                    let executor = cx.background_executor().clone();
                    owner.state.lock().session = Some(overlay.clone());

                    actions.fail_control.store(true, SeqCst);
                    let failed = cx.update(|cx| start(cx, &overlay));
                    wait(
                        &|| owner.long_capture_overlays(&failed).is_none(),
                        "placement failure must release the startup slot",
                        executor.clone(),
                    )
                    .await;
                    assert!(failed.is_cancelled());
                    assert!(Arc::ptr_eq(
                        owner.state.lock().session.as_ref().unwrap(),
                        &overlay
                    ));
                    assert_eq!(actions.hides.load(SeqCst), 0);
                    assert_eq!(backend.sessions.load(SeqCst), 0);
                    assert_eq!(actions.controls.load(SeqCst), 1);

                    actions.fail_control.store(false, SeqCst);
                    let timed_out = cx.update(|cx| start(cx, &overlay));
                    wait(
                        &|| actions.hides.load(SeqCst) == 1,
                        "timeout case must hide the overlay first",
                        executor.clone(),
                    )
                    .await;
                    assert!(owner.long_capture_overlays(&timed_out).is_some());
                    wait(
                        &|| owner.long_capture_overlays(&timed_out).is_none(),
                        "missing first frame must time out",
                        executor.clone(),
                    )
                    .await;
                    assert!(timed_out.is_cancelled());
                    assert_eq!(backend.sessions.load(SeqCst), 2);
                    assert_eq!(actions.restores.load(SeqCst), 1);
                    assert!(Arc::ptr_eq(
                        owner.state.lock().session.as_ref().unwrap(),
                        &overlay
                    ));
                    wait(
                        &|| owner.try_scroll_worker().is_ok(),
                        "timed out worker must drop its lock",
                        executor.clone(),
                    )
                    .await;

                    let cancelled = cx.update(|cx| start(cx, &overlay));
                    wait(
                        &|| backend.sessions.load(SeqCst) == 3,
                        "cancel case must begin collecting",
                        executor.clone(),
                    )
                    .await;
                    cx.update(|cx| owner.close_long_capture(Some(&cancelled), cx));
                    assert!(cancelled.is_cancelled());
                    wait(
                        &|| owner.long_capture_overlays(&cancelled).is_none(),
                        "cancel must clear the preparation marker",
                        executor.clone(),
                    )
                    .await;
                    assert_eq!(actions.restores.load(SeqCst), 2);
                    assert!(Arc::ptr_eq(
                        owner.state.lock().session.as_ref().unwrap(),
                        &overlay
                    ));
                    wait(
                        &|| owner.try_scroll_worker().is_ok(),
                        "cancelled worker must drop its lock",
                        executor.clone(),
                    )
                    .await;

                    let before_handoff = Instant::now();
                    let committed = cx.update(|cx| start(cx, &overlay));
                    wait(
                        &|| backend.sessions.load(SeqCst) == 4,
                        "commit case must wait for a frame",
                        executor.clone(),
                    )
                    .await;
                    assert!(Arc::ptr_eq(
                        owner.state.lock().session.as_ref().unwrap(),
                        &overlay
                    ));
                    *backend.deliver.lock() = Some(before_handoff);
                    wait(
                        &|| backend.deliver.lock().is_none(),
                        "the worker must receive the old sample",
                        executor.clone(),
                    )
                    .await;
                    executor.timer(Duration::from_millis(100)).await;
                    assert!(
                        owner.long_capture_overlays(&committed).is_some(),
                        "a pre-handoff sample must not commit"
                    );
                    *backend.deliver.lock() = Some(Instant::now());
                    wait(
                        &|| owner.state.lock().session.is_none(),
                        "first frame must commit the handoff",
                        executor.clone(),
                    )
                    .await;
                    assert!(!committed.is_cancelled());
                    assert_eq!(actions.borders.load(SeqCst), 3);
                    assert_eq!(actions.restores.load(SeqCst), 2);
                    cx.update(|cx| owner.close_long_capture(Some(&committed), cx));
                    wait(
                        &|| owner.try_scroll_worker().is_ok(),
                        "committed worker must drop its lock",
                        executor.clone(),
                    )
                    .await;

                    let overlay = make_overlay(2);
                    owner.state.lock().session = Some(overlay.clone());
                    let disabled = cx.update(|cx| start(cx, &overlay));
                    wait(
                        &|| backend.sessions.load(SeqCst) == 5,
                        "disable case must begin collecting",
                        executor.clone(),
                    )
                    .await;
                    manager.set_enabled(crate::EXT_CAPTURE_ID, false).unwrap();
                    wait(
                        &|| owner.long_capture_overlays(&disabled).is_none(),
                        "disabling must clear preparation",
                        executor,
                    )
                    .await;
                    assert!(disabled.is_cancelled());
                    assert_eq!(
                        actions.restores.load(SeqCst),
                        2,
                        "do not restore via a revoked generation"
                    );
                    cx.update(|cx| {
                        owner.close_overlay(None, cx);
                        cx.quit();
                    });
                })
                .detach();
            });
    }

    fn desktop() -> ScreenSnapshot {
        let bounds = ScreenRect {
            x: 0,
            y: 0,
            width: 64,
            height: 48,
        };
        let monitor = ScreenMonitor {
            id: 1,
            bounds,
            dpi: 96,
        };
        let frame = ScreenFrame::new(monitor, vec![255; 64 * 48 * 4]).unwrap();
        ScreenSnapshot::new(vec![frame], ScreenPoint { x: 0, y: 0 }).unwrap()
    }

    #[test]
    fn pin_lifecycle_cancels_old_generation() {
        let mut pins = super::PinState::<u32>::default();
        let first = pins.start();
        let second = pins.start();
        assert!(pins.open(first, 101));
        assert!(pins.open(second, 102));
        pins.remove(first);
        assert_eq!(pins.windows.values().copied().collect::<Vec<_>>(), [102]);

        let late = pins.start();
        assert_eq!(pins.close_all().collect::<Vec<_>>(), [102]);
        assert!(pins.windows.is_empty());
        let fresh = pins.start();
        assert!(!pins.open(late, 103));
        assert!(pins.open(fresh, 104));
        assert_eq!(pins.windows.values().copied().collect::<Vec<_>>(), [104]);
    }

    #[test]
    fn selection_pin_failure_keeps_editor() {
        let mut edit = OverlayEdit::default();
        let mut pins = super::PinState::<u32>::default();
        assert!(edit.begin_export(1).is_none());
        assert!(pins.windows.is_empty());

        let selection = desktop().frames()[0].monitor().bounds;
        edit.set_selection(selection, 1);
        assert!(edit.begin_export(2).is_some());
        assert_eq!(
            edit.finish_export(2, Err(NianovaError::Platform("cannot create a pin".into()))),
            ExportResult::KeepOpen
        );
        assert_eq!(edit.editor().unwrap().selection(), selection);
        assert!(edit.begin_export(3).is_some());
        let pin = pins.start();
        assert!(pins.open(pin, 101));
        assert_eq!(edit.finish_export(3, Ok(true)), ExportResult::Close);
        assert_eq!(pins.windows.values().copied().collect::<Vec<_>>(), [101]);
    }

    #[test]
    fn overlay_drag_uses_origin_monitor_scale() {
        let left = ScreenMonitor {
            id: 1,
            bounds: ScreenRect {
                x: -3000,
                y: 0,
                width: 3000,
                height: 1800,
            },
            dpi: 144,
        };
        assert_eq!(
            point_in_desktop(left, 1990.0, 40.0),
            ScreenPoint { x: -15, y: 60 }
        );
        assert_eq!(
            point_in_desktop(left, 2020.0, 160.0 / 3.0),
            ScreenPoint { x: 30, y: 80 }
        );
    }

    #[test]
    fn overlay_open_is_generation_scoped() {
        let mut lifetime = RequestLifetime::default();
        let first = lifetime.start().unwrap();
        assert!(lifetime.is_current(first));
        assert!(lifetime.start().is_none());
        lifetime.cancel();
        assert!(!lifetime.is_current(first));
        assert!(
            lifetime.start().is_none(),
            "old visibility must be restored first"
        );
        lifetime.finish(first);
        let second = lifetime.start().unwrap();
        lifetime.finish(first);
        assert!(!lifetime.is_current(first));
        assert!(lifetime.is_current(second));
        lifetime.cancel();
        lifetime.finish(second);
        assert!(!lifetime.is_current(second));
    }

    #[test]
    fn export_failure_or_cancel_keeps_selection() {
        let mut edit = OverlayEdit::default();
        let selection = ScreenRect {
            x: 0,
            y: 0,
            width: 25,
            height: 20,
        };
        edit.set_selection(selection, 1);
        assert!(edit.commit_text(ScreenPoint { x: 3, y: 4 }, "标注 ABC"));

        for (request, result) in [
            (1, Err(NianovaError::Platform("clipboard busy".into()))),
            (2, Ok(false)),
            (3, Err(NianovaError::Platform("disk I/O".into()))),
        ] {
            let snapshot = edit.begin_export(request).unwrap();
            assert_eq!(snapshot.selection(), selection);
            assert_eq!(
                edit.finish_export(request + 100, Ok(true)),
                ExportResult::Stale
            );
            assert_eq!(edit.finish_export(request, result), ExportResult::KeepOpen);
            assert_eq!(edit.editor().unwrap().annotations().len(), 1);
            assert_eq!(edit.editor().unwrap().selection(), selection);
        }
        assert!(edit.begin_export(4).is_some());
        assert_eq!(edit.finish_export(4, Ok(true)), ExportResult::Close);
    }

    #[test]
    fn ocr_windows_support_concurrent_requests_and_generation_scoped_cleanup() {
        // OCR result windows use PinState so selection OCR and pin-image OCR stay concurrent
        // instead of cancelling one another like single-slot selection exports do.
        let mut ocr_windows = super::PinState::<u32>::default();
        let first = ocr_windows.start();
        let second = ocr_windows.start();
        assert_ne!(first, second);
        assert!(ocr_windows.is_pending(first));
        assert!(ocr_windows.is_pending(second));
        assert!(ocr_windows.open(first, 201));
        assert!(ocr_windows.open(second, 202));
        assert!(ocr_windows.windows.len() == 2);

        ocr_windows.remove(first);
        assert!(!ocr_windows.is_pending(first));
        assert_eq!(ocr_windows.windows.len(), 1);

        // close_all closes open windows AND invalidates still-pending OCR crops/decodes.
        let pending = ocr_windows.start();
        assert_eq!(ocr_windows.close_all().collect::<Vec<_>>(), vec![202]);
        assert!(ocr_windows.windows.is_empty());
        assert!(!ocr_windows.open(pending, 203));

        assert!(
            (dpi_scale(ScreenMonitor {
                id: 1,
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                },
                dpi: 120,
            }) - 1.25)
                .abs()
                < f32::EPSILON
        );
    }

    #[test]
    fn text_editor_preserves_committed_unicode() {
        let desktop = desktop();
        let mut edit = OverlayEdit::default();
        edit.set_selection(desktop.frames()[0].monitor().bounds, 1);
        assert!(edit.commit_text(ScreenPoint { x: 7, y: 9 }, "标注 ABC"));
        assert!(
            matches!(edit.editor().unwrap().annotations(), [crate::Annotation::Text { origin, value, .. }] if *origin == ScreenPoint { x: 7, y: 9 } && value == "标注 ABC")
        );
    }
}

#[cfg(test)]
mod phase_m3_font_guard_tests {
    use super::{CaptureWindows, FontRenderGuard};
    use crate::compose;
    use crate::{Annotation, Editor};
    use nianova_ext_sdk::{ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot};
    use std::sync::{Arc, Barrier};

    fn warm_font_cache() {
        let bounds = ScreenRect {
            x: 0,
            y: 0,
            width: 200,
            height: 60,
        };
        let snapshot = ScreenSnapshot::new(
            vec![
                ScreenFrame::new(
                    ScreenMonitor {
                        id: 1,
                        bounds,
                        dpi: 96,
                    },
                    [255u8, 255, 255, 255].repeat(200 * 60),
                )
                .unwrap(),
            ],
            ScreenPoint { x: 0, y: 0 },
        )
        .unwrap();
        let mut editor = Editor::new(bounds);
        editor.push(Annotation::Text {
            origin: ScreenPoint { x: 4, y: 6 },
            value: "Guard 守卫测试".into(),
            color: [10, 20, 30],
            font_size: 20,
        });
        compose::compose_png(&snapshot, &editor).unwrap();
        assert!(compose::fonts_cache_loaded());
    }

    #[test]
    fn m3_font_render_guard_only_releases_when_last_guard_drops_and_idle() {
        let _serial = compose::fonts_test_guard();
        compose::release_font_cache();
        warm_font_cache();

        let windows = CaptureWindows::new(Arc::new(crate::CaptureService::default()));

        let g1 = FontRenderGuard::new(&windows);
        assert_eq!(windows.state.lock().active_renders, 1);
        let g2 = FontRenderGuard::new(&windows);
        assert_eq!(windows.state.lock().active_renders, 2);

        windows.release_fonts_if_idle();
        assert!(
            compose::fonts_cache_loaded(),
            "must not release fonts while render guards are active"
        );

        drop(g1);
        assert_eq!(windows.state.lock().active_renders, 1);
        assert!(compose::fonts_cache_loaded());

        drop(g2);
        assert_eq!(windows.state.lock().active_renders, 0);
        assert!(
            !compose::fonts_cache_loaded(),
            "last guard drop with no session must auto-release font cache"
        );
    }

    #[test]
    fn m3_font_render_guard_cross_thread_release_waits_for_last_guard() {
        let _serial = compose::fonts_test_guard();
        compose::release_font_cache();
        warm_font_cache();

        let windows = CaptureWindows::new(Arc::new(crate::CaptureService::default()));

        let held_by_thread = FontRenderGuard::new(&windows);
        let barrier = Arc::new(Barrier::new(2));
        let b = barrier.clone();
        let handle = std::thread::spawn(move || {
            let _inner_guard = held_by_thread;
            b.wait();
            // Keep _inner_guard alive until main thread finishes its check.
            std::thread::sleep(std::time::Duration::from_millis(150));
        });

        barrier.wait();
        windows.release_fonts_if_idle();
        assert!(
            compose::fonts_cache_loaded(),
            "fonts must stay loaded while another thread holds a render guard"
        );
        handle.join().unwrap();
        assert_eq!(windows.state.lock().active_renders, 0);
        assert!(!compose::fonts_cache_loaded());
    }
}
