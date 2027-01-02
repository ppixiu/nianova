//! Long capture windows and the background scroll controller.

use std::cell::Cell;
use std::future::{Future, poll_fn};
use std::path::Path;
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Context, DisplayId, FocusHandle,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, Role,
    StatefulInteractiveElement as _, Styled as _, Window, WindowBackgroundAppearance, WindowBounds,
    WindowKind, WindowOptions, canvas, div, img, open_window, point, px, size,
};
use nianova_ext_sdk::capture::RegionScroll;
use nianova_ext_sdk::{
    CapturedRegionFrame, ClipboardPayload, HostFileExporter, HostRegionCaptureSession,
    NianovaError, Result, ScreenMonitor, ScreenRect, ScrollTargetStatus,
};
use nianova_ui_sdk::{
    RestoreCaptureWindows, WindowCornerPreference, WindowSlotContext, prompt_save_png,
};
use parking_lot::{Condvar, Mutex};

use crate::overlay::{PlacedImage, display_images};
use crate::pin::PinAnchor;
use crate::stitch::ScrollThumbnail;
use crate::ui::{CaptureWindows, dpi_scale};
use crate::{CaptureImage, CaptureRuntime, ScrollStitcher, StitchStep};

const FRAME_WAIT: Duration = Duration::from_millis(20);
const EXIT_TAIL_WINDOW: Duration = Duration::from_millis(220);
// A posted traditional-window step has taken 360 ms to deliver its first frame.
const POSTED_EXIT_TAIL: Duration = Duration::from_millis(420);
const INITIAL_TIMEOUT: Duration = Duration::from_secs(4);
const REBUILD_RESERVE: Duration = Duration::from_millis(1100);
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(1);
const MAX_QUEUE_AGE: Duration = Duration::from_millis(400);
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(950);
const GAP_GRACE: Duration = Duration::from_millis(330);
const PREVIEW_INTERVAL: Duration = Duration::from_millis(34);
const UI_INTERVAL: Duration = Duration::from_millis(20);
const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(12);
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_millis(250);

const MANUAL_GUIDANCE: &str = "未确认自动滚动，请手动滚动目标窗口";
const REWIND_GUIDANCE: &str = "画面未对齐，请向上回滚至预览末尾，再小幅向下滚动";
const OUTSIDE_GUIDANCE: &str = "请移回无遮挡的目标选区";
const FRESH_GUIDANCE: &str = "等待新画面，可在目标选区内轻滚";
const LIMIT_GUIDANCE: &str = "已达最大高度";
const STALE_GUIDANCE: &str = "尚未收到可用新画面，请停一下再轻滚";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollMode {
    Automatic,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunState {
    Running,
    Paused,
    Finish,
    Failed,
    Cancel,
}

#[derive(Clone, Copy)]
struct Startup {
    hidden_at: Instant,
    deadline: Instant,
}

struct StartedRegionCapture {
    session: Box<dyn HostRegionCaptureSession>,
    started_at: Instant,
    first: CapturedRegionFrame,
}

struct ScrollState {
    mode: ScrollMode,
    run: RunState,
    revision: u64,
    changed_at: Option<Instant>,
    preparing: bool,
    control_overlaps: bool,
    startup: Option<Startup>,
    error: Option<String>,
    pending_result: Option<ResultPreview>,
    message: &'static str,
    dimensions: (u32, u32),
    preview: Option<(PlacedImage, (u32, u32))>,
    preview_published_at: Option<Instant>,
}

pub(crate) struct ScrollCapture {
    runtime: Arc<CaptureRuntime>,
    context: WindowSlotContext,
    monitor: ScreenMonitor,
    region: ScreenRect,
    target_window: u64,
    state: Mutex<ScrollState>,
    changed: Condvar,
    windows: Mutex<Vec<AnyWindowHandle>>,
}

impl ScrollCapture {
    #[allow(dead_code, reason = "retains the automatic constructor")]
    pub(crate) fn new(
        runtime: Arc<CaptureRuntime>,
        context: WindowSlotContext,
        monitor: ScreenMonitor,
        region: ScreenRect,
    ) -> Self {
        Self::with_mode(
            runtime,
            context,
            monitor,
            region,
            crate::LongCaptureMode::Automatic,
        )
    }

    pub(crate) fn with_mode(
        runtime: Arc<CaptureRuntime>,
        context: WindowSlotContext,
        monitor: ScreenMonitor,
        region: ScreenRect,
        mode: crate::LongCaptureMode,
    ) -> Self {
        let mode = match mode {
            crate::LongCaptureMode::Automatic => ScrollMode::Automatic,
            crate::LongCaptureMode::Manual => ScrollMode::Manual,
        };
        Self {
            runtime,
            context,
            monitor,
            region,
            target_window: 0,
            state: Mutex::new(ScrollState {
                mode,
                run: RunState::Running,
                revision: 0,
                changed_at: None,
                preparing: false,
                control_overlaps: false,
                startup: None,
                error: None,
                pending_result: None,
                message: "正在准备长截图…",
                dimensions: (0, 0),
                preview: None,
                preview_published_at: None,
            }),
            changed: Condvar::new(),
            windows: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn with_target_window(mut self, window_id: u64) -> Self {
        self.target_window = window_id;
        self
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        !self.runtime.is_active() || self.state.lock().run == RunState::Cancel
    }

    pub(crate) fn cancel(&self, cx: &mut App) {
        {
            let mut state = self.state.lock();
            state.run = RunState::Cancel;
            state.preview = None;
            state.pending_result = None;
        }
        self.changed.notify_all();
        self.close_surfaces(cx);
    }

    fn close_surfaces(&self, cx: &mut App) {
        self.close_surfaces_except(None, cx);
    }

    fn close_surfaces_except(&self, retained: Option<AnyWindowHandle>, cx: &mut App) {
        let mut windows = self.windows.lock();
        let mut removed = std::mem::take(&mut *windows);
        if let Some(retained) = retained {
            removed.retain(|handle| *handle != retained);
            windows.push(retained);
        }
        cx.defer(move |cx| {
            for handle in removed {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
    }

    pub(crate) fn open(self: Arc<Self>, owner: Arc<CaptureWindows>, cx: &mut App) {
        cx.spawn(async move |cx| {
            let mut restore = None;
            let result = self.run(&owner, &mut restore, cx).await;
            if owner.long_capture_overlays(&self).is_some() {
                let feedback = result.err().map(|error| {
                    tracing::warn!(stage = "handoff", "long capture startup failed");
                    format!("长截图启动失败：{error}。可重试。")
                });
                cx.update(|cx| owner.close_long_capture(Some(&self), cx));
                if self.runtime.is_active()
                    && let Some(restore) = restore
                {
                    cx.update(restore).await;
                }
                cx.update(|cx| owner.restore_long_capture(&self, feedback, cx));
            }
        })
        .detach();
    }

    async fn run(
        self: &Arc<Self>,
        owner: &Arc<CaptureWindows>,
        restore: &mut Option<RestoreCaptureWindows>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if self.is_cancelled() {
            return Ok(());
        }
        let start = Instant::now();
        let deadline = start + INITIAL_TIMEOUT;
        self.state.lock().preparing = true;
        let (display, display_bounds, work) = cx
            .update(|cx| {
                let display_id = self
                    .context
                    .window_actions
                    .capture_display_id(self.monitor, cx)?;
                let display = cx
                    .displays()
                    .into_iter()
                    .find(|display| display.id() == display_id)?;
                Some((display_id, display.bounds(), display.visible_bounds()))
            })
            .ok_or_else(|| NianovaError::Platform("长截图所在的显示器已断开".into()))?;
        let scale = dpi_scale(self.monitor);
        let bounds = self.monitor.bounds;
        let selection = Bounds::new(
            point(
                display_bounds.left()
                    + px((i64::from(self.region.x) - i64::from(bounds.x)) as f32 / scale),
                display_bounds.top()
                    + px((i64::from(self.region.y) - i64::from(bounds.y)) as f32 / scale),
            ),
            size(
                px(self.region.width as f32 / scale),
                px(self.region.height as f32 / scale),
            ),
        );
        let placement = control_placement(selection, work);
        let control_bounds = physical_bounds(placement, display_bounds, self.monitor);
        self.state.lock().control_overlaps =
            crate::editor::intersection(control_bounds, self.region).is_some();
        let capture = Arc::clone(self);
        let view_owner = Arc::downgrade(owner);
        let opening = cx.update(|cx| {
            open_window(
                options(placement, display, WindowBackgroundAppearance::Opaque),
                cx,
                move |window, cx| {
                    capture.windows.lock().push(window.window_handle());
                    cx.new(|cx| ScrollControlView::new(capture, view_owner, window, cx))
                },
            )
        });
        let (control, view) = before_startup_deadline(opening, deadline, cx)
            .await?
            .map_err(open_error)?;
        let weak = view.downgrade();
        drop(view);
        if !self
            .show_surface(control, control_bounds, true, cx)
            .await
            .inspect_err(|_| {
                tracing::warn!(stage = "control_placement", "long capture startup failed");
            })?
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(NianovaError::Platform("等待长截图控制栏就绪超时".into()));
        }

        // The optional native outline has no pixels inside the capture region.
        let actions = &self.context.window_actions;
        let border = actions
            .show_capture_border(self.monitor, self.region)
            .ok()
            .flatten();
        let Some(overlays) = owner.long_capture_overlays(self) else {
            return Ok(());
        };
        *restore = Some(
            cx.update(|cx| actions.hide_capture_overlays(overlays, control, cx))
                .await
                .inspect_err(|_| {
                    tracing::warn!(stage = "hide_overlays", "long capture startup failed");
                })?,
        );
        if self.is_cancelled() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(NianovaError::Platform("准备长截图采集超时".into()));
        }
        let hidden_at = Instant::now();
        tracing::debug!(
            elapsed_ms = ms(hidden_at - start),
            "long capture overlays hidden"
        );
        self.state.lock().startup = Some(Startup {
            hidden_at,
            deadline,
        });
        let capture = Arc::clone(self);
        let worker_owner = Arc::clone(owner);
        let worker = std::thread::Builder::new()
            .name("nianova-scroll-stitch".into())
            .spawn(move || {
                let _worker = worker_owner.try_scroll_worker()?;
                capture.collect()
            })
            .map_err(|err| NianovaError::Platform(format!("无法启动长截图线程：{err}")))?;

        let result = async {
            while !worker.is_finished() {
                if self.is_cancelled() {
                    return Ok(None);
                }
                let (preparing, has_frame) = {
                    let state = self.state.lock();
                    (state.preparing, state.dimensions.1 > 0)
                };
                if preparing && has_frame {
                    if !cx.update(|cx| owner.commit_long_capture(self, cx)) {
                        return Ok(None);
                    }
                    *restore = None;
                    let mut state = self.state.lock();
                    state.preparing = false;
                    state.message = if state.mode == ScrollMode::Automatic {
                        FRESH_GUIDANCE
                    } else {
                        ""
                    };
                    // The clean anchor and queued samples already belong to this stream.
                    self.changed.notify_all();
                    tracing::debug!(
                        elapsed_ms = ms(start.elapsed()),
                        "long capture handoff committed"
                    );
                } else if preparing && Instant::now() >= deadline {
                    tracing::warn!(
                        stage = "first_frame",
                        "long capture startup deadline elapsed"
                    );
                    return Err(NianovaError::Platform("等待长截图首帧超时".into()));
                }
                cx.update(|cx| refresh_control(control, &weak, cx));
                cx.background_executor().timer(CONTROL_POLL_INTERVAL).await;
            }
            worker
                .join()
                .map_err(|_| NianovaError::Platform("长截图线程异常退出".into()))?
        }
        .await;
        drop(border);
        let result = match result {
            Ok(Some(result)) if !self.is_cancelled() => result,
            Ok(_) => return Ok(()),
            Err(error) => {
                self.report_run_error(owner, control, &weak, &error, cx);
                return Err(error);
            }
        };

        self.present_result(Arc::downgrade(owner), control, weak, result, cx)
            .await;
        Ok(())
    }

    async fn present_result(
        self: &Arc<Self>,
        owner: Weak<CaptureWindows>,
        control: AnyWindowHandle,
        view: gpui_kit::WeakEntity<ScrollControlView>,
        result: ResultPreview,
        cx: &mut AsyncApp,
    ) {
        let opened = self.open_result(owner, result.clone(), cx).await;
        if self.is_cancelled() {
            return;
        }
        match opened {
            Ok(Some(handle)) => cx.update(|cx| self.close_surfaces_except(Some(handle), cx)),
            Ok(None) => {}
            Err(error) => {
                {
                    let mut state = self.state.lock();
                    state.run = RunState::Failed;
                    state.error = Some(format!("打开结果失败：{error}"));
                    state.pending_result = Some(result);
                }
                cx.update(|cx| {
                    self.close_surfaces_except(Some(control), cx);
                    refresh_control(control, &view, cx);
                });
            }
        }
    }

    async fn open_result(
        self: &Arc<Self>,
        owner: Weak<CaptureWindows>,
        result: ResultPreview,
        cx: &mut AsyncApp,
    ) -> Result<Option<AnyWindowHandle>> {
        if self.is_cancelled() {
            return Ok(None);
        }
        let (display, display_bounds, work) = cx
            .update(|cx| {
                let id = self
                    .context
                    .window_actions
                    .capture_display_id(self.monitor, cx)?;
                let display = cx
                    .displays()
                    .into_iter()
                    .find(|display| display.id() == id)?;
                Some((id, display.bounds(), display.visible_bounds()))
            })
            .ok_or_else(|| NianovaError::Platform("长截图所在的显示器已断开".into()))?;
        let width = px(480.0).min(work.size.width);
        let height = px(480.0).min(work.size.height);
        let bounds = Bounds::new(
            point(
                work.left() + (work.size.width - width) / 2.0,
                work.top() + (work.size.height - height) / 2.0,
            ),
            size(width, height),
        );
        let capture = Arc::clone(self);
        let (handle, _) = cx
            .update(|cx| {
                open_window(
                    options(bounds, display, WindowBackgroundAppearance::Opaque),
                    cx,
                    move |window, cx| {
                        cx.new(|cx| ScrollResultView::new(capture, owner, result, window, cx))
                    },
                )
            })
            .await
            .map_err(open_error)?;
        let rect = physical_bounds(bounds, display_bounds, self.monitor);
        Ok(self
            .show_surface(handle, rect, false, cx)
            .await?
            .then_some(handle))
    }

    fn report_run_error(
        &self,
        owner: &CaptureWindows,
        control: AnyWindowHandle,
        view: &gpui_kit::WeakEntity<ScrollControlView>,
        error: &NianovaError,
        cx: &mut AsyncApp,
    ) {
        if self.is_cancelled() || owner.long_capture_overlays(self).is_some() {
            return;
        }
        {
            let mut state = self.state.lock();
            state.run = RunState::Failed;
            state.error = Some(format!("长截图失败：{error}"));
        }
        cx.update(|cx| refresh_control(control, view, cx));
    }

    async fn show_surface(
        &self,
        handle: AnyWindowHandle,
        bounds: ScreenRect,
        controls: bool,
        cx: &mut AsyncApp,
    ) -> Result<bool> {
        if self.is_cancelled() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            return Ok(false);
        }
        if !controls {
            self.windows.lock().push(handle);
        }
        let actions = &self.context.window_actions;
        let _ = handle.update(cx, |_, window, cx| {
            actions.apply_window_corner_preference(window, WindowCornerPreference::DoNotRound, cx);
        });
        cx.update(|cx| {
            actions.show_long_capture_surface(
                handle,
                ScreenMonitor {
                    bounds,
                    ..self.monitor
                },
                controls.then_some(self.region),
                cx,
            )
        })
        .await?;
        Ok(!self.is_cancelled())
    }

    fn running_revision(&self, revision: u64) -> Option<parking_lot::MutexGuard<'_, ScrollState>> {
        let state = self.state.lock();
        (self.runtime.is_active() && state.run == RunState::Running && state.revision == revision)
            .then_some(state)
    }

    fn show_message(&self, revision: u64, message: &'static str) {
        if let Some(mut state) = self.running_revision(revision) {
            state.message = message;
        }
    }

    fn manual_fallback(&self, revision: u64, message: &'static str) {
        if let Some(mut state) = self.running_revision(revision) {
            state.mode = ScrollMode::Manual;
            state.revision += 1;
            state.changed_at = Some(Instant::now());
            state.message = message;
            tracing::debug!(revision, "long capture switched to manual");
        }
    }

    fn observe_automatic_target(
        &self,
        revision: u64,
        auto: &mut AutomaticScroll,
        session: &mut dyn HostRegionCaptureSession,
    ) -> Result<bool> {
        self.apply_target_status(self.target_status(), revision, auto, session)
    }

    fn target_status(&self) -> ScrollTargetStatus {
        if self.target_window == 0 || self.state.lock().control_overlaps {
            return ScrollTargetStatus::Unavailable;
        }
        self.runtime
            .screen_capture
            .scroll_target_status(self.target_window, self.region)
            .unwrap_or(ScrollTargetStatus::Unavailable)
    }

    fn apply_target_status(
        &self,
        status: ScrollTargetStatus,
        revision: u64,
        auto: &mut AutomaticScroll,
        session: &mut dyn HostRegionCaptureSession,
    ) -> Result<bool> {
        match status {
            ScrollTargetStatus::Ready
            | ScrollTargetStatus::Uncovered {
                pointer_inside: true,
                ..
            } => {
                if let Some((_, previous)) = auto.last_confirmed_motion
                    && !matches!(status, ScrollTargetStatus::Uncovered { foreground, .. } if foreground == previous)
                {
                    auto.last_confirmed_motion = None;
                }
                if auto.outside || auto.exit_tail_until.is_some() {
                    let resumed_at = Instant::now();
                    session.reset_stream(true)?;
                    auto.resume(self.region, resumed_at);
                    tracing::debug!(stage = "target_resumed", "long capture stream resumed");
                    self.show_message(revision, FRESH_GUIDANCE);
                }
                Ok(true)
            }
            ScrollTargetStatus::Uncovered {
                pointer_inside: false,
                foreground,
            } => {
                self.show_message(revision, OUTSIDE_GUIDANCE);
                let now = Instant::now();
                if auto.can_drain_on_exit(now, foreground) {
                    if auto.exit_tail_until.is_none() {
                        tracing::debug!(
                            stage = "pointer_exit_tail",
                            "long capture stopped injecting and is draining"
                        );
                        auto.exit_tail_until = Some(now + EXIT_TAIL_WINDOW);
                    }
                    Ok(true)
                } else {
                    auto.leave(session)?;
                    Ok(false)
                }
            }
            ScrollTargetStatus::Outside => {
                auto.leave(session)?;
                self.show_message(revision, OUTSIDE_GUIDANCE);
                Ok(false)
            }
            ScrollTargetStatus::Unavailable => {
                if auto.exit_tail_until.is_some() {
                    auto.leave(session)?;
                } else {
                    self.manual_fallback(revision, MANUAL_GUIDANCE);
                }
                Ok(false)
            }
        }
    }

    fn update_preview(
        &self,
        revision: u64,
        stitcher: &ScrollStitcher,
        thumbnail: &mut ScrollThumbnail,
        progress: &mut StitchProgress,
    ) -> Result<()> {
        let tiles = preview_tiles(thumbnail.update(stitcher)?)?;
        if let Some(mut state) = self.running_revision(revision) {
            let dimensions = stitcher.dimensions();
            state.dimensions = dimensions;
            let published_at = Instant::now();
            state.preview = tiles.into_iter().next().map(|tile| (tile, dimensions));
            state.preview_published_at = Some(published_at);
            if let Some((tile, _)) = &state.preview {
                progress.publications += 1;
                if published_at >= progress.next_preview_log {
                    tracing::debug!(
                        width = dimensions.0,
                        height = dimensions.1,
                        thumbnail_width = tile.bounds.width,
                        thumbnail_height = tile.bounds.height,
                        "long capture thumbnail published"
                    );
                    progress.next_preview_log = published_at + PROGRESS_LOG_INTERVAL;
                }
            }
        }
        Ok(())
    }

    fn first_frame(&self, startup: Option<Startup>) -> Result<Option<StartedRegionCapture>> {
        let deadline = startup.map_or_else(|| Instant::now() + INITIAL_TIMEOUT, |s| s.deadline);
        let retry_at = deadline - REBUILD_RESERVE;
        let mut last_drop = None;
        for attempt in 1..=2 {
            if self.is_cancelled() {
                return Ok(None);
            }
            let started_at = Instant::now();
            if started_at >= deadline {
                break;
            }
            let mut session = match self
                .runtime
                .screen_capture
                .start_region_session(self.monitor.id, self.region)
            {
                Ok(session) => session,
                Err(_) if attempt == 1 && Instant::now() < deadline => {
                    tracing::warn!(
                        stage = "session_create",
                        attempt,
                        "rebuilding long capture session"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        stage = "session_create",
                        attempt,
                        "long capture startup failed"
                    );
                    return Err(error);
                }
            };
            tracing::debug!(
                stage = "session_create",
                attempt,
                elapsed_ms = ms(started_at.elapsed()),
                "long capture session ready"
            );
            // Give a slow conversion the remaining time if creation already used the retry reserve.
            let wait_until = if attempt == 1 && Instant::now() < retry_at {
                retry_at
            } else {
                deadline
            };
            loop {
                if self.is_cancelled() {
                    return Ok(None);
                }
                let now = Instant::now();
                if now >= wait_until {
                    break;
                }
                match session.next_frame(FRAME_WAIT.min(wait_until - now)) {
                    Ok(Some(frame)) => {
                        let now = Instant::now();
                        let sampled = frame.captured_at();
                        let delivered = frame.delivered_at();
                        let reason = if frame.bounds() != self.region {
                            Some("region")
                        } else if sampled > now
                            || delivered > now
                            || startup.is_some() && delivered < sampled
                        {
                            Some("invalid_time")
                        } else if startup.is_some_and(|s| sampled < s.hidden_at) {
                            Some("before_hidden")
                        } else if startup.is_some() && sampled < started_at {
                            Some("before_session")
                        } else if now >= deadline {
                            Some("deadline")
                        } else if delivered >= sampled
                            && now.saturating_duration_since(delivered) > MAX_QUEUE_AGE
                        {
                            Some("delivery_backlog")
                        } else {
                            None
                        };
                        if let Some(reason) = reason {
                            last_drop = Some(reason);
                            trace_drop(&frame, reason, true);
                        } else {
                            tracing::debug!(
                                attempt,
                                width = self.region.width,
                                height = self.region.height,
                                conversion_ms = ms(delivered.saturating_duration_since(sampled)),
                                "long capture clean first frame"
                            );
                            return Ok(Some(StartedRegionCapture {
                                session,
                                started_at,
                                first: frame,
                            }));
                        }
                    }
                    Ok(None) => {}
                    Err(_) if attempt == 1 && Instant::now() < deadline => {
                        tracing::warn!(
                            stage = "first_delivery",
                            attempt,
                            "region stream failed before first frame"
                        );
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(
                            stage = "first_delivery",
                            attempt,
                            "long capture startup failed"
                        );
                        return Err(error);
                    }
                }
            }
            drop(session);
            if attempt == 1 && Instant::now() < deadline {
                tracing::debug!(
                    stage = "first_delivery",
                    attempt,
                    "rebuilding long capture session"
                );
            }
        }
        tracing::warn!(
            stage = "first_delivery",
            ?last_drop,
            "long capture startup deadline elapsed"
        );
        Err(NianovaError::Platform("等待长截图首帧超时".into()))
    }

    fn collect(self: &Arc<Self>) -> Result<Option<ResultPreview>> {
        if self.is_cancelled() {
            return Ok(None);
        }
        let backend = &self.runtime.screen_capture;
        let startup = self.state.lock().startup;
        let Some(StartedRegionCapture {
            mut session,
            started_at,
            first,
        }) = self.first_frame(startup)?
        else {
            return Ok(None);
        };
        let mut conversion_time = first
            .delivered_at()
            .saturating_duration_since(first.captured_at())
            .min(INITIAL_TIMEOUT);
        let mut first = Some(first);
        let mut stitcher = ScrollStitcher::new();
        let mut revision = 0;
        let mut mode = self.state.lock().mode;
        let mut stream_running = true;
        let mut auto = AutomaticScroll::new(self.region);
        let mut last_sample: Option<CapturedRegionFrame> = None;
        let mut last_usable_at = Instant::now();
        let mut thumbnail = ScrollThumbnail::default();
        let mut progress = StitchProgress::new();
        let mut preview_dirty = false;
        let mut preview_at = Instant::now();
        let mut gap_since: Option<Instant> = None;
        let mut end_message = "";
        loop {
            if !self.runtime.is_active() {
                return Ok(None);
            }
            let (run, next_mode, next_revision, changed_at, preparing) = {
                let state = self.state.lock();
                (
                    state.run,
                    state.mode,
                    state.revision,
                    state.changed_at,
                    state.preparing,
                )
            };
            if matches!(run, RunState::Cancel | RunState::Failed) {
                return Ok(None);
            }
            if run == RunState::Finish {
                break;
            }
            if next_revision != revision {
                let running = run == RunState::Running;
                let resumed_at = Instant::now();
                if stream_running != running || auto.outside || auto.exit_tail_until.is_some() {
                    session.reset_stream(running)?;
                    stream_running = running;
                }
                revision = next_revision;
                mode = next_mode;
                tracing::debug!(revision, ?run, ?mode, "long capture control changed");
                auto.resume(self.region, resumed_at);
                gap_since = None;
                preview_dirty |= stitcher.dimensions().1 != 0;
            }
            if run == RunState::Paused {
                let mut state = self.state.lock();
                if state.run == RunState::Paused && state.revision == revision {
                    self.changed.wait_for(&mut state, FRAME_WAIT);
                }
                continue;
            }

            let has_frame = stitcher.dimensions().1 != 0;
            if preparing && has_frame {
                let mut state = self.state.lock();
                if state.preparing && state.run == RunState::Running {
                    self.changed.wait_for(&mut state, FRAME_WAIT);
                }
                continue;
            }
            let automatic = mode == ScrollMode::Automatic;
            let check_target = automatic && has_frame;
            if preview_dirty && Instant::now() >= preview_at {
                self.update_preview(revision, &stitcher, &mut thumbnail, &mut progress)?;
                preview_dirty = false;
                preview_at = Instant::now() + PREVIEW_INTERVAL;
            }
            if check_target && !self.observe_automatic_target(revision, &mut auto, &mut *session)? {
                gap_since = None;
                let mut state = self.state.lock();
                if state.run == RunState::Running && state.revision == revision {
                    self.changed.wait_for(&mut state, FRAME_WAIT);
                }
                continue;
            }
            let initial = first.is_some();
            let sample = if initial {
                first.take()
            } else {
                let mut wait = if preview_dirty {
                    FRAME_WAIT.min(preview_at.saturating_duration_since(Instant::now()))
                } else {
                    FRAME_WAIT
                };
                if let Some(deadline) = auto.exit_tail_until {
                    wait = wait.min(deadline.saturating_duration_since(Instant::now()));
                }
                if let Some(pulse) = auto
                    .pulse
                    .as_ref()
                    .filter(|pulse| pulse.last_sample_at.is_some())
                    && auto.bottom_since.is_none()
                {
                    let due = pulse.next_due(auto.paced_cadence(pulse, conversion_time));
                    if let Some(remaining) = due.checked_duration_since(Instant::now()) {
                        wait = wait.min(remaining);
                    }
                }
                session.next_frame(wait).inspect_err(|_| {
                    tracing::warn!(stage = "continuous_delivery", "long capture stream failed");
                })?
            };
            if self.running_revision(revision).is_none() {
                continue;
            }
            let sample = sample.filter(|frame| {
                if initial {
                    return true;
                }
                let now = Instant::now();
                let sampled = frame.captured_at();
                let delivered = frame.delivered_at();
                let reason = if frame.bounds() != self.region {
                    Some("region")
                } else if sampled > now
                    || delivered > now
                    || startup.is_some() && delivered < sampled
                {
                    Some("invalid_time")
                } else if startup.is_some() && sampled < started_at {
                    Some("before_session")
                } else if changed_at.is_some_and(|changed| sampled < changed)
                    || automatic && auto.fresh_after.is_some_and(|start| sampled < start)
                {
                    Some("before_revision")
                } else if last_sample
                    .as_ref()
                    .is_some_and(|last| frame.same_sample(last))
                {
                    Some("duplicate")
                } else if last_sample.as_ref().is_some_and(|last| {
                    sampled <= last.captured_at()
                        || delivered >= sampled && delivered <= last.delivered_at()
                }) {
                    Some("out_of_order")
                } else if delivered >= sampled
                    && now.saturating_duration_since(delivered) > MAX_QUEUE_AGE
                {
                    Some("delivery_backlog")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    progress.rejected += 1;
                    trace_drop(frame, reason, false);
                    if now.duration_since(last_usable_at) >= MAX_SAMPLE_AGE
                        && let Some(mut state) = self.running_revision(revision)
                        && state.message.is_empty()
                    {
                        state.message = STALE_GUIDANCE;
                    }
                }
                reason.is_none()
            });
            if let Some(frame) = sample {
                let was_draining = auto.exit_tail_until.is_some();
                let mut status = ScrollTargetStatus::Ready;
                let mut checked_at_commit = false;
                let footer_revision = stitcher.footer_revision();
                let match_start = Instant::now();
                let step = stitcher.push_frame_guarded(&frame, || {
                    if check_target {
                        status = self.target_status();
                        checked_at_commit = true;
                    }
                    let can_commit = match status {
                        ScrollTargetStatus::Ready
                        | ScrollTargetStatus::Uncovered {
                            pointer_inside: true,
                            ..
                        } => auto.exit_tail_until.is_none(),
                        ScrollTargetStatus::Uncovered {
                            pointer_inside: false,
                            foreground,
                        } => auto.can_drain_on_exit(Instant::now(), foreground),
                        _ => false,
                    };
                    if can_commit {
                        self.running_revision(revision)
                    } else {
                        None
                    }
                })?;
                progress.slowest_match = progress.slowest_match.max(match_start.elapsed());
                // Mismatch and limit decisions can return without invoking the commit guard.
                if check_target && !checked_at_commit {
                    status = self.target_status();
                }
                if !self.apply_target_status(status, revision, &mut auto, &mut *session)? {
                    gap_since = None;
                    continue;
                }
                if step.is_none() || was_draining && auto.exit_tail_until.is_none() {
                    continue;
                }
                let now = Instant::now();
                let sampled_at = frame.captured_at();
                let Some(mut state) = self.running_revision(revision) else {
                    continue;
                };
                last_usable_at = now;
                let conversion = frame
                    .delivered_at()
                    .saturating_duration_since(sampled_at)
                    .min(INITIAL_TIMEOUT);
                conversion_time = conversion.max((conversion_time * 3 + conversion) / 4);
                last_sample = Some(frame);
                match step {
                    Some(StitchStep::Initial | StitchStep::Appended { .. }) => {
                        progress.dimensions = stitcher.dimensions();
                        if let Some(StitchStep::Appended { added_rows, .. }) = step {
                            progress.appended += 1;
                            progress.added_rows += u64::from(added_rows);
                        }
                        if !preparing {
                            state.dimensions = stitcher.dimensions();
                            if auto.exit_tail_until.is_none() {
                                state.message = "";
                            }
                        }
                        preview_dirty = true;
                        gap_since = None;
                        auto.ready = true;
                        auto.static_probe_at = None;
                        // Frames from the preceding animation can still extend the image.
                        // Only post-dispatch samples can acknowledge this step.
                        if auto.exit_tail_until.is_none()
                            && let (Some(pulse), Some(StitchStep::Appended { added_rows, .. })) =
                                (&mut auto.pulse, step)
                            && sampled_at >= pulse.sent_at
                        {
                            pulse.record_motion(sampled_at, added_rows);
                            auto.last_confirmed_motion = match status {
                                ScrollTargetStatus::Uncovered {
                                    pointer_inside: true,
                                    foreground,
                                } => Some((sampled_at, foreground)),
                                _ => None,
                            };
                        }
                        if auto.bottom_since.is_some() {
                            auto.bottom_since = Some(now);
                        }
                    }
                    Some(StitchStep::NoChange) => {
                        progress.unchanged += 1;
                        preview_dirty |= footer_revision != stitcher.footer_revision();
                        auto.ready = true;
                        auto.static_probe_at = None;
                        if auto.exit_tail_until.is_none()
                            && (gap_since.take().is_some()
                                || state.message == REWIND_GUIDANCE
                                || state.message == FRESH_GUIDANCE
                                || state.message == STALE_GUIDANCE)
                        {
                            state.message = "";
                        }
                    }
                    Some(StitchStep::MismatchTooFast | StitchStep::BackScrolled) => {
                        if step == Some(StitchStep::BackScrolled) {
                            progress.rewound += 1;
                        } else {
                            progress.mismatches += 1;
                        }
                        gap_since.get_or_insert(now);
                        auto.ready = false;
                    }
                    Some(StitchStep::LimitReached { total_height: 0 }) => {
                        return Err(NianovaError::InvalidInput("长截图首帧超过像素上限".into()));
                    }
                    Some(StitchStep::LimitReached { .. }) => {
                        state.run = RunState::Finish;
                        end_message = LIMIT_GUIDANCE;
                        break;
                    }
                    None => {}
                }
            }

            let now = Instant::now();
            progress.report_if_due(now);
            if stitcher.dimensions().1 == 0 {
                continue;
            }
            if preview_dirty && (preparing || now >= preview_at) {
                self.update_preview(revision, &stitcher, &mut thumbnail, &mut progress)?;
                preview_dirty = false;
                preview_at = Instant::now() + PREVIEW_INTERVAL;
            }
            if preparing {
                continue;
            }
            if auto.exit_tail_until.is_some() {
                continue;
            }
            if let Some(since) = gap_since {
                if now.duration_since(since) >= auto.gap_grace {
                    if automatic {
                        self.manual_fallback(revision, REWIND_GUIDANCE);
                    } else {
                        self.show_message(revision, REWIND_GUIDANCE);
                    }
                }
                continue;
            }
            if !automatic {
                continue;
            }
            if let Some(since) = auto.bottom_since {
                if since.elapsed() >= auto.drain_interval(conversion_time)
                    && let Some(mut state) = self.running_revision(revision)
                {
                    state.run = RunState::Finish;
                    end_message = "已滚动到底部";
                    break;
                }
                continue;
            }
            if let Some(pulse) = &auto.pulse {
                if let Some(sampled_at) = pulse.last_sample_at {
                    let cadence = auto.paced_cadence(pulse, conversion_time);
                    let age = now.saturating_duration_since(sampled_at);
                    let freshness = cadence
                        + auto
                            .read_period
                            .saturating_mul(2)
                            .max(Duration::from_millis(100));
                    // Meet the rate limit from the dispatch time. Continued animation
                    // may supply fresh rows without continually moving the deadline.
                    if now < pulse.next_due(cadence) || age > freshness {
                        if age >= auto.response_timeout + conversion_time {
                            tracing::debug!(
                                stage = "stale_scroll_feedback",
                                "long capture fell back to manual"
                            );
                            self.manual_fallback(revision, MANUAL_GUIDANCE);
                        }
                        continue;
                    }
                } else {
                    if now.duration_since(pulse.sent_at) >= auto.response_timeout + conversion_time
                    {
                        tracing::debug!(
                            stage = "scroll_response",
                            conversion_ms = ms(conversion_time),
                            "long capture fell back to manual"
                        );
                        self.manual_fallback(revision, MANUAL_GUIDANCE);
                    }
                    continue;
                }
            }
            if auto
                .static_probe_at
                .is_some_and(|deadline| now >= deadline + conversion_time)
            {
                // A resumed WGC stream may emit nothing while the target is static.
                // Try one small directed scroll against the last accepted stitch anchor.
                auto.static_probe_at = None;
                auto.wheel_delta = -30;
                auto.ready = true;
            }
            if !auto.ready {
                if now >= auto.next_attempt {
                    let mut state = self.state.lock();
                    if state.run == RunState::Running
                        && state.revision == revision
                        && state.message.is_empty()
                    {
                        state.message = FRESH_GUIDANCE;
                    }
                }
                continue;
            }
            if now < auto.next_attempt {
                continue;
            }
            let dispatch_status = self.target_status();
            if !self.apply_target_status(dispatch_status, revision, &mut auto, &mut *session)?
                || auto.exit_tail_until.is_some()
            {
                gap_since = None;
                continue;
            }
            let dispatch_foreground = match dispatch_status {
                ScrollTargetStatus::Uncovered {
                    pointer_inside: true,
                    foreground,
                } => Some(foreground),
                _ => None,
            };
            let capture = Arc::downgrade(self);
            // 1 records a clean pointer exit. 2 also blocks any tail read after
            // an obscured or unverified target was observed during dispatch.
            let interrupted = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let current = {
                let interrupted = Arc::clone(&interrupted);
                Arc::new(move || {
                    capture.upgrade().is_some_and(|capture| {
                        if capture.running_revision(revision).is_none() {
                            return false;
                        }
                        match capture.target_status() {
                            ScrollTargetStatus::Ready if dispatch_foreground.is_none() => {
                                interrupted.load(std::sync::atomic::Ordering::Acquire) == 0
                            }
                            ScrollTargetStatus::Uncovered {
                                pointer_inside: true,
                                foreground,
                            } if dispatch_foreground
                                .is_none_or(|expected| expected == foreground) =>
                            {
                                interrupted.load(std::sync::atomic::Ordering::Acquire) == 0
                            }
                            ScrollTargetStatus::Uncovered {
                                pointer_inside: false,
                                foreground,
                            } if dispatch_foreground
                                .is_none_or(|expected| expected == foreground) =>
                            {
                                interrupted.fetch_max(1, std::sync::atomic::Ordering::AcqRel);
                                false
                            }
                            _ => {
                                interrupted.store(2, std::sync::atomic::Ordering::Release);
                                false
                            }
                        }
                    })
                })
            };
            let delta = auto.paced_wheel_delta();
            let attempted_at = Instant::now();
            let outcome = backend.scroll_region(self.target_window, self.region, delta, current);
            if self.running_revision(revision).is_none() {
                continue;
            }
            if let Ok(RegionScroll::Sent(sent_at)) = outcome {
                tracing::trace!(
                    delta,
                    ?sent_at,
                    previous_rows = auto.pulse.as_ref().map_or(0, |pulse| pulse.rows),
                    dispatch_ms = ms(sent_at.saturating_duration_since(attempted_at)),
                    "long capture scroll step sent"
                );
                if let Some(pulse) = &auto.pulse {
                    auto.average_rows = auto.smoothed_rows(pulse.rows);
                }
                // A posted wheel may reach the target after the pointer leaves.
                // Record confirmed dispatch before rechecking whether to drain or stop.
                auto.wheel_delta = delta;
                auto.ready = false;
                auto.pulse = Some(ScrollPulse {
                    attempted_at,
                    foreground: dispatch_foreground,
                    ..ScrollPulse::new(sent_at)
                });
            }
            let interruption = interrupted.load(std::sync::atomic::Ordering::Acquire);
            if interruption != 0 || matches!(outcome, Ok(RegionScroll::OutsideTarget)) {
                let status = self.target_status();
                if interruption < 2
                    && matches!(
                        status,
                        ScrollTargetStatus::Uncovered {
                            pointer_inside: false,
                            ..
                        }
                    )
                {
                    self.apply_target_status(status, revision, &mut auto, &mut *session)?;
                } else {
                    auto.leave(&mut *session)?;
                    self.show_message(revision, OUTSIDE_GUIDANCE);
                }
                continue;
            }
            if !self.observe_automatic_target(revision, &mut auto, &mut *session)?
                || auto.exit_tail_until.is_some()
            {
                gap_since = None;
                continue;
            }
            match outcome {
                Ok(RegionScroll::Sent(_)) => self.show_message(revision, ""),
                Ok(RegionScroll::AtEnd) => {
                    if stitcher.dimensions().1 <= self.region.height {
                        self.manual_fallback(revision, MANUAL_GUIDANCE);
                        continue;
                    }
                    auto.bottom_since = Some(Instant::now());
                }
                Ok(RegionScroll::OutsideTarget) => continue,
                Ok(RegionScroll::Unavailable) | Err(_) => {
                    tracing::debug!(
                        stage = "scroll_dispatch",
                        backend_error = outcome.is_err(),
                        "long capture fell back to manual"
                    );
                    self.manual_fallback(revision, MANUAL_GUIDANCE)
                }
            }
        }
        if stitcher.dimensions().1 == 0 {
            return Ok(None);
        }
        {
            let mut state = self.state.lock();
            if state.run != RunState::Finish || !self.runtime.is_active() {
                return Ok(None);
            }
            state.message = "正在生成长图…";
        }
        drop(session);
        if self.is_cancelled() {
            return Ok(None);
        }
        let preview = stitcher
            .preview_rgba(480, 8192)
            .ok_or_else(|| NianovaError::Platform("无法生成长图预览".into()))?;
        let preview_size = (preview.0, preview.1);
        let tiles = preview_tiles(preview)?;
        let image = stitcher.finish()?;
        Ok(Some(ResultPreview {
            image,
            tiles,
            preview_size,
            message: end_message,
        }))
    }
}

struct StitchProgress {
    dimensions: (u32, u32),
    appended: u64,
    added_rows: u64,
    unchanged: u64,
    mismatches: u64,
    rewound: u64,
    rejected: u64,
    publications: u64,
    slowest_match: Duration,
    last_reported: u64,
    next_report: Instant,
    next_preview_log: Instant,
}

impl StitchProgress {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            dimensions: (0, 0),
            appended: 0,
            added_rows: 0,
            unchanged: 0,
            mismatches: 0,
            rewound: 0,
            rejected: 0,
            publications: 0,
            slowest_match: Duration::ZERO,
            last_reported: 0,
            next_report: now,
            next_preview_log: now,
        }
    }

    fn report_if_due(&mut self, now: Instant) {
        let observed = self.appended
            + self.unchanged
            + self.mismatches
            + self.rewound
            + self.rejected
            + self.publications;
        if now >= self.next_report && observed != self.last_reported {
            self.report(false);
            self.last_reported = observed;
            self.next_report = now + PROGRESS_LOG_INTERVAL;
        }
    }

    fn report(&self, final_report: bool) {
        tracing::debug!(
            final_report,
            width = self.dimensions.0,
            height = self.dimensions.1,
            appended = self.appended,
            added_rows = self.added_rows,
            unchanged = self.unchanged,
            mismatches = self.mismatches,
            rewound = self.rewound,
            rejected = self.rejected,
            thumbnails = self.publications,
            slowest_match_ms = ms(self.slowest_match),
            "long capture stitch progress"
        );
    }
}

impl Drop for StitchProgress {
    fn drop(&mut self) {
        self.report(true);
    }
}

struct AutomaticScroll {
    ready: bool,
    wheel_delta: i32,
    pulse: Option<ScrollPulse>,
    bottom_since: Option<Instant>,
    exit_tail_until: Option<Instant>,
    last_confirmed_motion: Option<(Instant, u64)>,
    viewport_height: u32,
    average_rows: u32,
    read_period: Duration,
    gap_grace: Duration,
    response_timeout: Duration,
    next_attempt: Instant,
    outside: bool,
    fresh_after: Option<Instant>,
    static_probe_at: Option<Instant>,
}

impl AutomaticScroll {
    fn new(region: ScreenRect) -> Self {
        let pixels = u64::from(region.width) * u64::from(region.height);
        let read_period = Duration::from_millis(pixels.div_ceil(100_000).max(25));
        Self {
            ready: false,
            wheel_delta: if region.height < 160 { -30 } else { -45 },
            pulse: None,
            bottom_since: None,
            exit_tail_until: None,
            last_confirmed_motion: None,
            viewport_height: region.height,
            average_rows: (region.height.min(800) / 16).max(1),
            read_period,
            gap_grace: GAP_GRACE.max(read_period * 3),
            response_timeout: RESPONSE_TIMEOUT.max(read_period * 3),
            next_attempt: Instant::now() + UI_INTERVAL,
            outside: false,
            fresh_after: None,
            static_probe_at: None,
        }
    }

    fn leave(&mut self, session: &mut dyn HostRegionCaptureSession) -> Result<()> {
        if !self.outside {
            session.reset_stream(false)?;
            self.outside = true;
            self.pulse = None;
            self.bottom_since = None;
            self.exit_tail_until = None;
            self.last_confirmed_motion = None;
        }
        Ok(())
    }

    fn can_drain_on_exit(&self, now: Instant, foreground: u64) -> bool {
        !self.outside
            && self
                .last_confirmed_motion
                .is_some_and(|(sampled, previous_foreground)| {
                    if foreground != previous_foreground {
                        return false;
                    }
                    now < self.exit_tail_until.unwrap_or_else(|| {
                        (sampled + EXIT_TAIL_WINDOW)
                            .max(self.pending_exit_until(now, foreground).unwrap_or(sampled))
                    })
                })
    }

    fn pending_exit_until(&self, now: Instant, foreground: u64) -> Option<Instant> {
        let (sampled, confirmed) = self.last_confirmed_motion?;
        let pulse = self.pulse.as_ref()?;
        (foreground == confirmed
            && pulse.last_sample_at.is_none()
            && pulse.foreground == Some(foreground)
            && (sampled..=now).contains(&pulse.sent_at))
        .then_some(pulse.sent_at + POSTED_EXIT_TAIL)
    }

    fn resume(&mut self, region: ScreenRect, now: Instant) {
        *self = Self::new(region);
        self.fresh_after = Some(now);
        self.static_probe_at = Some(now + self.drain_interval(Duration::ZERO));
    }

    fn drain_interval(&self, conversion_time: Duration) -> Duration {
        let response = self
            .pulse
            .as_ref()
            .map_or(Duration::ZERO, |pulse| pulse.response_latency);
        (self.read_period + self.read_period.max(response) + conversion_time)
            .max(Duration::from_millis(120))
    }

    fn cadence(&self, pulse: &ScrollPulse, conversion_time: Duration) -> Duration {
        // Target at most about one viewport per second, capped for tall captures.
        let rows_per_second = u64::from(self.viewport_height.clamp(1, 800));
        let movement_budget =
            Duration::from_millis((u64::from(pulse.rows) * 1000).div_ceil(rows_per_second));
        movement_budget
            .max(self.read_period + conversion_time)
            .max(pulse.response_latency)
            .max(Duration::from_millis(36))
    }

    fn smoothed_rows(&self, rows: u32) -> u32 {
        // Attribute an animation's burst across steps rather than charging all
        // trailing rows to whichever input happened to precede their delivery.
        let ceiling = (self.viewport_height.min(800) / 8).max(1);
        (self.average_rows * 3 + rows.min(ceiling)).div_ceil(4)
    }

    fn paced_cadence(&self, pulse: &ScrollPulse, conversion_time: Duration) -> Duration {
        // A genuinely large displacement still gets the full safety delay.
        // Normal feedback mixes this step with the completed-step average.
        if pulse.rows > self.viewport_height / 3 {
            return self.cadence(pulse, conversion_time);
        }
        let rows = self.smoothed_rows(pulse.rows).max(self.average_rows);
        self.cadence(&ScrollPulse { rows, ..*pulse }, conversion_time)
    }

    fn paced_wheel_delta(&self) -> i32 {
        self.next_wheel_delta(self.average_rows).clamp(-30, -24)
    }

    fn next_wheel_delta(&self, moved_rows: u32) -> i32 {
        let desired = (self.viewport_height / 10).clamp(1, 48);
        let magnitude = self.wheel_delta.unsigned_abs();
        if moved_rows > desired + desired / 4 {
            return -((magnitude * desired / moved_rows).clamp(15, 60) as i32);
        }
        if moved_rows < desired / 2 {
            let limit = if self.viewport_height < 160 { 30 } else { 60 };
            return -((magnitude + 5).min(limit) as i32);
        }
        self.wheel_delta
    }
}

#[derive(Clone, Copy)]
struct ScrollPulse {
    sent_at: Instant,
    attempted_at: Instant,
    foreground: Option<u64>,
    last_sample_at: Option<Instant>,
    response_latency: Duration,
    rows: u32,
}

impl ScrollPulse {
    fn new(sent_at: Instant) -> Self {
        Self {
            sent_at,
            attempted_at: sent_at,
            foreground: None,
            last_sample_at: None,
            response_latency: Duration::ZERO,
            rows: 0,
        }
    }

    fn next_due(&self, cadence: Duration) -> Instant {
        // Account for the time spent resolving the target and querying UIA
        // without allowing closely spaced actual dispatches.
        (self.attempted_at + cadence).max(self.sent_at + Duration::from_millis(36))
    }

    fn record_motion(&mut self, sampled_at: Instant, added_rows: u32) {
        if self.last_sample_at.is_none() {
            self.response_latency = sampled_at.duration_since(self.sent_at);
        }
        self.last_sample_at = Some(sampled_at);
        self.rows = self.rows.saturating_add(added_rows);
    }
}

fn ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

fn trace_drop(frame: &CapturedRegionFrame, reason: &str, initial: bool) {
    let sampled = frame.captured_at();
    let delivered = frame.delivered_at();
    tracing::trace!(
        reason,
        initial,
        sample_age_ms = ms(sampled.elapsed()),
        conversion_ms = ms(delivered.saturating_duration_since(sampled)),
        queue_age_ms = ms(delivered.elapsed()),
        "long capture frame dropped"
    );
}

fn open_error(error: impl std::fmt::Display) -> NianovaError {
    NianovaError::Platform(format!("无法打开长截图窗口：{error}"))
}

async fn before_startup_deadline<F: Future>(
    opening: F,
    deadline: Instant,
    cx: &AsyncApp,
) -> Result<F::Output> {
    let mut opening = pin!(opening);
    let mut timeout = pin!(
        cx.background_executor()
            .timer(deadline.saturating_duration_since(Instant::now()))
    );
    poll_fn(|cx| {
        if let Poll::Ready(opened) = opening.as_mut().poll(cx) {
            Poll::Ready(Ok(opened))
        } else if timeout.as_mut().poll(cx).is_ready() {
            Poll::Ready(Err(NianovaError::Platform(
                "等待长截图控制栏打开超时".into(),
            )))
        } else {
            Poll::Pending
        }
    })
    .await
}

fn options(
    bounds: Bounds<Pixels>,
    display: DisplayId,
    background: WindowBackgroundAppearance,
) -> WindowOptions {
    WindowOptions {
        kind: WindowKind::PopUp,
        titlebar: None,
        show: false,
        focus: false,
        display_id: Some(display),
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: background,
        ..Default::default()
    }
}

fn physical_bounds(
    bounds: Bounds<Pixels>,
    display: Bounds<Pixels>,
    monitor: ScreenMonitor,
) -> ScreenRect {
    let scale = dpi_scale(monitor);
    ScreenRect {
        x: monitor.bounds.x + ((bounds.left() - display.left()).as_f32() * scale).round() as i32,
        y: monitor.bounds.y + ((bounds.top() - display.top()).as_f32() * scale).round() as i32,
        width: (bounds.size.width.as_f32() * scale).round().max(1.0) as u32,
        height: (bounds.size.height.as_f32() * scale).round().max(1.0) as u32,
    }
}

fn control_placement(selection: Bounds<Pixels>, work: Bounds<Pixels>) -> Bounds<Pixels> {
    let gap = px(8.0);
    let right = (selection.right() + gap).max(work.left());
    let left = (selection.left() - gap).min(work.right());
    let side_height = px(520.0).min(work.size.height);
    let side_y = selection
        .top()
        .max(work.top())
        .min(work.bottom() - side_height);
    for (space, on_right) in [(work.right() - right, true), (left - work.left(), false)] {
        if space >= px(164.0) {
            let width = space.min(px(224.0));
            let x = if on_right { right } else { left - width };
            return Bounds::new(point(x, side_y), size(width, side_height));
        }
    }

    let below = (selection.bottom() + gap).max(work.top());
    let above = (selection.top() - gap).min(work.bottom());
    let width = px(336.0).min(work.size.width);
    let x = selection.left().max(work.left()).min(work.right() - width);
    for (space, is_below) in [(work.bottom() - below, true), (above - work.top(), false)] {
        if space >= px(144.0) {
            let height = space.min(px(400.0));
            let y = if is_below { below } else { above - height };
            return Bounds::new(point(x, y), size(width, height));
        }
    }

    // The host checks actual window geometry and requires capture exclusion for overlap.
    let height = px(192.0).min(work.size.height);
    [
        point(work.right() - width, work.bottom() - height),
        point(work.left(), work.bottom() - height),
        point(work.right() - width, work.top()),
        point(work.left(), work.top()),
    ]
    .into_iter()
    .map(|origin| Bounds::new(origin, size(width, height)))
    .min_by(|a, b| {
        let overlap = |placed: &Bounds<Pixels>| {
            let w = (placed.right().min(selection.right()) - placed.left().max(selection.left()))
                .as_f32()
                .max(0.0);
            let h = (placed.bottom().min(selection.bottom()) - placed.top().max(selection.top()))
                .as_f32()
                .max(0.0);
            w * h
        };
        overlap(a).total_cmp(&overlap(b))
    })
    .expect("control placement includes work-area corners")
}

fn preview_tiles((width, height, rgba): (u32, u32, Vec<u8>)) -> Result<Vec<PlacedImage>> {
    display_images(
        ScreenRect {
            x: 0,
            y: 0,
            width,
            height,
        },
        &rgba,
    )
}

fn bind_close(
    capture: &Arc<ScrollCapture>,
    owner: &Weak<CaptureWindows>,
    window: &mut Window,
    cx: &mut App,
) {
    let capture = Arc::downgrade(capture);
    let owner = owner.clone();
    window.on_window_should_close(cx, move |_, cx| {
        if let (Some(owner), Some(capture)) = (owner.upgrade(), capture.upgrade()) {
            owner.close_long_capture(Some(&capture), cx);
        }
        false
    });
}

fn refresh_control(
    handle: AnyWindowHandle,
    view: &gpui_kit::WeakEntity<ScrollControlView>,
    cx: &mut App,
) {
    if handle
        .update(cx, |_, window, cx| {
            let _ = view.update(cx, |view, cx| view.update_progress(window, cx));
        })
        .is_err()
    {
        let view = view.clone();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = view.update(cx, |view, cx| view.update_progress(window, cx));
            });
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ScrollControlSnapshot {
    mode: ScrollMode,
    run: RunState,
    preparing: bool,
    message: &'static str,
    dimensions: (u32, u32),
}

struct ScrollControlView {
    capture: Arc<ScrollCapture>,
    owner: Weak<CaptureWindows>,
    focus: FocusHandle,
    preview: Option<(PlacedImage, (u32, u32))>,
    preview_published_at: Option<Instant>,
    rendered: Option<ScrollControlSnapshot>,
    painted_size: Rc<Cell<Option<(u32, u32)>>>,
    next_paint_log: Rc<Cell<Instant>>,
}

impl ScrollControlView {
    fn new(
        capture: Arc<ScrollCapture>,
        owner: Weak<CaptureWindows>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Nianova 长截图");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        bind_close(&capture, &owner, window, cx);
        cx.on_release(|view, cx| {
            if let Some((preview, _)) = view.preview.take() {
                cx.drop_image(preview.image, None);
            }
            tracing::debug!(last_painted = ?view.painted_size.get(), "long capture control released");
        })
        .detach();
        Self {
            capture,
            owner,
            focus,
            preview: None,
            preview_published_at: None,
            rendered: None,
            painted_size: Rc::new(Cell::new(None)),
            next_paint_log: Rc::new(Cell::new(Instant::now())),
        }
    }

    fn update_progress(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut state = self.capture.state.lock();
        let current = ScrollControlSnapshot {
            mode: state.mode,
            run: state.run,
            preparing: state.preparing,
            message: state.message,
            dimensions: state.dimensions,
        };
        let preview = state.preview.take();
        if preview.is_some() {
            self.preview_published_at = state.preview_published_at.take();
        }
        drop(state);
        let has_preview = preview.is_some();
        if let Some(preview) = preview
            && let Some((old, _)) = self.preview.replace(preview)
        {
            cx.drop_image(old.image, Some(&mut *window));
        }
        if has_preview || self.rendered != Some(current) {
            self.rendered = Some(current);
            window.refresh();
            cx.notify();
        }
    }

    fn change(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut ScrollState),
    ) {
        {
            let mut state = self.capture.state.lock();
            if !state.preparing && matches!(state.run, RunState::Running | RunState::Paused) {
                update(&mut state);
                state.revision += 1;
                state.changed_at = Some(Instant::now());
            }
        }
        self.capture.changed.notify_all();
        self.update_progress(window, cx);
    }

    fn retry_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.capture.is_cancelled() {
            return;
        }
        let result = {
            let mut state = self.capture.state.lock();
            let Some(result) = state.pending_result.take() else {
                return;
            };
            state.run = RunState::Finish;
            state.error = None;
            result
        };
        self.update_progress(window, cx);
        let capture = Arc::clone(&self.capture);
        let owner = self.owner.clone();
        let control = window.window_handle();
        cx.spawn(async move |view, cx| {
            capture
                .present_result(owner, control, view, result, cx)
                .await;
        })
        .detach();
    }

    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(owner) = self.owner.upgrade() {
            owner.close_long_capture(Some(&self.capture), cx);
        }
        window.remove_window();
    }
}

impl Render for ScrollControlView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.capture.state.lock();
        let mode = state.mode;
        let run = state.run;
        let (width, height) = state.dimensions;
        let status = if let Some(error) = &state.error {
            error.as_str()
        } else if run == RunState::Paused {
            "已暂停"
        } else if !state.message.is_empty() {
            state.message
        } else if run == RunState::Finish {
            "正在完成长截图…"
        } else if mode == ScrollMode::Automatic {
            "正在自动滚动"
        } else {
            "请在选区内手动向下滚动"
        };
        let status = status.to_owned();
        let retry = state.pending_result.is_some();
        let disabled = state.preparing || matches!(run, RunState::Finish | RunState::Failed);
        drop(state);
        let theme = cx.theme();
        let viewport = window.viewport_size();
        let narrow = viewport.width < px(308.0);
        let padding = if viewport.height < px(200.0) {
            6.0
        } else {
            8.0
        };
        let gap = 4.0;
        let header_height = 50.0;
        let button_height = 28.0;
        let rows = if narrow && !retry { 2.0 } else { 1.0 };
        let toolbar_height = rows * button_height + (rows - 1.0) * gap;
        let content_width = (viewport.width.as_f32() - 2.0 * (padding + 1.0)).max(0.0);
        let preview_height = (viewport.height.as_f32()
            - 2.0 * (padding + 1.0)
            - 2.0 * gap
            - header_height
            - toolbar_height)
            .max(0.0);
        let button_width = if narrow {
            (content_width - gap) / 2.0
        } else {
            (content_width - 3.0 * gap) / 4.0
        };
        let preview = self.preview.as_ref().and_then(|(tile, dimensions)| {
            if preview_height < 1.0 || content_width < 1.0 {
                return None;
            }
            let dimensions = *dimensions;
            let (width, height) = (dimensions.0 as f32, dimensions.1 as f32);
            let scale = (content_width / width)
                .min(preview_height / height)
                .min(1.0);
            let image = Arc::clone(&tile.image);
            let published_at = self.preview_published_at;
            let painted_size = Rc::clone(&self.painted_size);
            let next_paint_log = Rc::clone(&self.next_paint_log);
            Some(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        if window
                            .paint_image(bounds, bounds, Default::default(), image, 0, false)
                            .is_ok()
                        {
                            let previous = painted_size.replace(Some(dimensions));
                            let now = Instant::now();
                            if previous != Some(dimensions) && now >= next_paint_log.get() {
                                tracing::debug!(
                                    width = dimensions.0,
                                    height = dimensions.1,
                                    painted_width_dp = bounds.size.width.as_f32(),
                                    painted_height_dp = bounds.size.height.as_f32(),
                                    publish_to_paint_ms = ?published_at.map(|at| ms(now.duration_since(at))),
                                    "long capture control preview painted"
                                );
                                next_paint_log.set(now + PROGRESS_LOG_INTERVAL);
                            }
                        }
                    },
                )
                .w(px((width * scale).max(1.0)))
                .h(px((height * scale).max(1.0))),
            )
        });
        div()
            .id("long-capture-control")
            .role(Role::Group)
            .track_focus(&self.focus)
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close(window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .gap(px(gap))
            .p(px(padding))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_sm()
            .child(
                div()
                    .h(px(header_height))
                    .flex_shrink_0()
                    .child(div().line_height(px(16.0)).line_clamp(2).child(status))
                    .child(
                        div()
                            .line_height(px(16.0))
                            .child(format!("{width} × {height} px")),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .items_start()
                    .justify_center()
                    .bg(theme.muted)
                    .children(preview),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .flex_shrink_0()
                    .gap(px(gap))
                    .children((!retry).then(|| {
                        Button::new("long-capture-mode")
                            .small()
                            .w(px(button_width.floor()))
                            .h(px(button_height))
                            .disabled(disabled)
                            .label(if mode == ScrollMode::Automatic {
                                "切换手动"
                            } else {
                                "切换自动"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.change(window, cx, |state| {
                                    state.mode = if state.mode == ScrollMode::Automatic {
                                        ScrollMode::Manual
                                    } else {
                                        ScrollMode::Automatic
                                    };
                                    state.message = "";
                                })
                            }))
                    }))
                    .children((!retry).then(|| {
                        Button::new("long-capture-pause")
                            .small()
                            .w(px(button_width.floor()))
                            .h(px(button_height))
                            .disabled(disabled)
                            .label(if run == RunState::Paused {
                                "继续"
                            } else {
                                "暂停"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.change(window, cx, |state| {
                                    state.run = if state.run == RunState::Paused {
                                        RunState::Running
                                    } else {
                                        RunState::Paused
                                    };
                                    state.message = "";
                                })
                            }))
                    }))
                    .children((!retry).then(|| {
                        Button::new("long-capture-finish")
                            .small()
                            .w(px(button_width.floor()))
                            .h(px(button_height))
                            .primary()
                            .disabled(disabled || height == 0)
                            .label("完成")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.change(window, cx, |state| {
                                    state.run = RunState::Finish;
                                    state.message = "";
                                })
                            }))
                    }))
                    .children(retry.then(|| {
                        Button::new("long-capture-retry-result")
                            .small()
                            .w(px((content_width - gap - button_width).floor()))
                            .h(px(button_height))
                            .primary()
                            .label("重试打开结果")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.retry_result(window, cx)),
                            )
                    }))
                    .child(
                        Button::new("long-capture-cancel")
                            .small()
                            .w(px(button_width.floor()))
                            .h(px(button_height))
                            .label("取消")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    ),
            )
    }
}

#[derive(Clone)]
struct ResultPreview {
    image: CaptureImage,
    tiles: Vec<PlacedImage>,
    preview_size: (u32, u32),
    message: &'static str,
}

struct ScrollFileExporter(Arc<ScrollCapture>);

impl HostFileExporter for ScrollFileExporter {
    fn write_export(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if self.0.is_cancelled() {
            return Err(NianovaError::PermissionDenied("长截图已关闭".into()));
        }
        self.0.runtime.file_exporter.write_export(path, bytes)
    }
}

struct ScrollResultView {
    capture: Arc<ScrollCapture>,
    owner: Weak<CaptureWindows>,
    focus: FocusHandle,
    result: ResultPreview,
    busy: bool,
    feedback: Option<String>,
}

impl ScrollResultView {
    fn new(
        capture: Arc<ScrollCapture>,
        owner: Weak<CaptureWindows>,
        result: ResultPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Nianova 长截图预览");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        bind_close(&capture, &owner, window, cx);
        cx.on_release(|view, cx| {
            for tile in view.result.tiles.drain(..) {
                cx.drop_image(tile.image, None);
            }
        })
        .detach();
        Self {
            capture,
            owner,
            focus,
            result,
            busy: false,
            feedback: None,
        }
    }

    fn action(&mut self, action: ResultAction, cx: &mut Context<Self>) {
        if self.busy || self.capture.is_cancelled() {
            return;
        }
        let capture = Arc::clone(&self.capture);
        let image = self.result.image.clone();
        let task = match action {
            ResultAction::Copy => {
                let capture = Arc::clone(&capture);
                cx.background_executor().spawn(async move {
                    if capture.is_cancelled() {
                        return Ok(false);
                    }
                    capture
                        .runtime
                        .clipboard
                        .write_payload(&ClipboardPayload::ImagePng {
                            png_bytes: image.png_bytes.as_ref().to_vec(),
                            width: image.width,
                            height: image.height,
                        })
                        .map(|_| true)
                })
            }
            ResultAction::Save => prompt_save_png(
                Arc::new(ScrollFileExporter(Arc::clone(&capture))),
                image.png_bytes,
                cx,
            ),
            ResultAction::Pin => {
                let Some(owner) = self.owner.upgrade() else {
                    return;
                };
                owner.pin_scroll_image(
                    image,
                    Arc::clone(&capture),
                    PinAnchor {
                        selection: capture.region,
                        monitor: capture.monitor,
                    },
                    Arc::clone(&capture.runtime),
                    capture.context.clone(),
                    cx,
                )
            }
        };
        self.busy = true;
        self.feedback = None;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = task.await;
            if capture.is_cancelled() {
                return;
            }
            let _ = view.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(true) => {
                        if let Some(message) = action.success_message() {
                            capture.runtime.notifier.notify(message);
                        }
                        if let Some(owner) = this.owner.upgrade() {
                            owner.close_long_capture(Some(&capture), cx);
                        }
                    }
                    Ok(false) => {}
                    Err(error) => this.feedback = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(owner) = self.owner.upgrade() {
            owner.close_long_capture(Some(&self.capture), cx);
        }
        window.remove_window();
    }
}

#[derive(Clone, Copy)]
enum ResultAction {
    Copy,
    Save,
    Pin,
}

impl ResultAction {
    fn success_message(self) -> Option<&'static str> {
        match self {
            Self::Copy => Some("长截图已复制到剪贴板"),
            Self::Save => Some("长截图已保存"),
            Self::Pin => None,
        }
    }
}

impl Render for ScrollResultView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (width, height) = self.result.preview_size;
        let scale =
            ((window.viewport_size().width.as_f32() - 36.0) / width as f32).clamp(0.01, 1.0);
        let image = &self.result.image;
        let status = self
            .feedback
            .as_deref()
            .unwrap_or(self.result.message)
            .to_owned();
        let tiles = self.result.tiles.iter().enumerate().map(|(i, tile)| {
            img(Arc::clone(&tile.image))
                .id(("long-capture-result-tile", i))
                .absolute()
                .left(px(tile.bounds.x as f32 * scale))
                .top(px(tile.bounds.y as f32 * scale))
                .w(px(tile.bounds.width as f32 * scale))
                .h(px(tile.bounds.height as f32 * scale))
        });
        div()
            .id("long-capture-result")
            .role(Role::Group)
            .track_focus(&self.focus)
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close(window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_sm()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap_2()
                    .child(format!("{} × {} px", image.width, image.height))
                    .child(status),
            )
            .child(
                div()
                    .id("long-capture-preview-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .bg(theme.muted)
                    .child(
                        div()
                            .relative()
                            .mx_auto()
                            .w(px(width as f32 * scale))
                            .h(px(height as f32 * scale))
                            .children(tiles),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("long-result-copy")
                            .small()
                            .primary()
                            .label("复制")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.action(ResultAction::Copy, cx)),
                            ),
                    )
                    .child(
                        Button::new("long-result-save")
                            .small()
                            .label("保存")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.action(ResultAction::Save, cx)),
                            ),
                    )
                    .child(
                        Button::new("long-result-pin")
                            .small()
                            .label("贴图")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.action(ResultAction::Pin, cx)),
                            ),
                    )
                    .child(
                        Button::new("long-result-ocr")
                            .small()
                            .label("OCR")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(owner) = this.owner.upgrade() {
                                    owner.ocr_pin_image(this.result.image.clone(), window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("long-result-close")
                            .small()
                            .label("关闭 (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: u64 = 42;

    fn viewport() -> ScreenRect {
        ScreenRect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        }
    }

    #[test]
    fn capture_control_stays_clear_of_selection_at_mixed_dpi() {
        use crate::editor::intersection;

        for (id, dpi, x, y) in [
            (1, 96, 0, 0),
            (2, 144, -1920, -240),
            (3, 120, 1920, -60),
            (4, 192, -3840, 140),
        ] {
            let monitor = ScreenMonitor {
                id,
                dpi,
                bounds: ScreenRect {
                    x,
                    y,
                    width: 1920,
                    height: 1080,
                },
            };
            let scale = dpi_scale(monitor);
            let display = Bounds::new(
                point(px(-64.), px(24.)),
                size(px(1920. / scale), px(1080. / scale)),
            );
            // Touch two monitor edges and keep the control entirely within the monitor.
            let selection = Bounds::new(display.origin, size(px(360.), px(250.)));
            let region = physical_bounds(selection, display, monitor);
            assert_eq!((region.x, region.y), (x, y));
            assert_eq!(region.width, (360. * scale).round() as u32);
            assert_eq!(region.height, (250. * scale).round() as u32);
            let control = physical_bounds(control_placement(selection, display), display, monitor);
            assert_eq!(intersection(monitor.bounds, control), Some(control));
            assert_eq!(intersection(region, control), None);
        }
    }

    #[test]
    fn exit_tail_uses_a_fixed_deadline_and_requires_the_confirmed_foreground() {
        let mut auto = AutomaticScroll::new(viewport());
        let now = Instant::now();
        assert!(!auto.can_drain_on_exit(now, TARGET));
        auto.last_confirmed_motion = Some((now, TARGET));
        assert!(auto.can_drain_on_exit(now + Duration::from_millis(219), TARGET));
        assert!(!auto.can_drain_on_exit(now + Duration::from_millis(220), TARGET));
        assert!(!auto.can_drain_on_exit(now, TARGET + 1));
        let exit = now + Duration::from_millis(100);
        auto.exit_tail_until = Some(exit + EXIT_TAIL_WINDOW);
        assert!(auto.can_drain_on_exit(exit + Duration::from_millis(219), TARGET));
        assert!(!auto.can_drain_on_exit(exit + Duration::from_millis(220), TARGET));
        auto.resume(viewport(), exit);
        assert!(!auto.can_drain_on_exit(exit, TARGET));
        assert_eq!(auto.fresh_after, Some(exit));
    }

    #[test]
    fn slow_posted_step_grants_exit_eligibility_without_extending_the_tail() {
        let mut auto = AutomaticScroll::new(viewport());
        let confirmed_at = Instant::now();
        let sent_at = confirmed_at + Duration::from_millis(50);
        let exit = sent_at + Duration::from_millis(360);
        let mut pending = ScrollPulse::new(sent_at);
        pending.foreground = Some(TARGET);
        auto.pulse = Some(pending);
        assert!(!auto.can_drain_on_exit(exit, TARGET));

        auto.last_confirmed_motion = Some((confirmed_at, TARGET));
        assert!(auto.can_drain_on_exit(exit, TARGET));
        assert!(!auto.can_drain_on_exit(exit, TARGET + 1));
        assert!(auto.can_drain_on_exit(sent_at + Duration::from_millis(419), TARGET));
        assert!(!auto.can_drain_on_exit(sent_at + Duration::from_millis(420), TARGET));

        pending.foreground = Some(TARGET + 1);
        auto.pulse = Some(pending);
        assert!(!auto.can_drain_on_exit(exit, TARGET));
        pending.foreground = Some(TARGET);
        pending.record_motion(sent_at + Duration::from_millis(5), 26);
        auto.pulse = Some(pending);
        assert!(!auto.can_drain_on_exit(exit, TARGET));

        auto.pulse = Some(ScrollPulse {
            foreground: Some(TARGET),
            ..ScrollPulse::new(sent_at)
        });
        auto.exit_tail_until = Some(exit + EXIT_TAIL_WINDOW);
        assert!(auto.can_drain_on_exit(exit + Duration::from_millis(219), TARGET));
        assert!(!auto.can_drain_on_exit(exit + Duration::from_millis(220), TARGET));
        assert!(!auto.can_drain_on_exit(exit, TARGET + 1));
    }

    #[test]
    fn cadence_uses_accumulated_motion_and_conversion_without_waiting_for_stillness() {
        let mut region = viewport();
        region.width = 900;
        region.height = 750;
        let mut auto = AutomaticScroll::new(region);
        let sent = Instant::now();
        let mut pulse = ScrollPulse::new(sent);
        pulse.record_motion(sent + Duration::from_millis(23), 15);
        assert_eq!(
            auto.cadence(&pulse, Duration::ZERO),
            Duration::from_millis(36)
        );
        pulse.record_motion(sent + Duration::from_millis(56), 30);
        assert_eq!(
            auto.cadence(&pulse, Duration::ZERO),
            Duration::from_millis(60)
        );
        assert_eq!(
            auto.cadence(&pulse, Duration::from_millis(80)),
            Duration::from_millis(105)
        );
        let mut slow = ScrollPulse::new(sent);
        slow.record_motion(sent + Duration::from_millis(175), 15);
        assert_eq!(
            auto.cadence(&slow, Duration::ZERO),
            Duration::from_millis(175)
        );

        assert_eq!(auto.wheel_delta, -45);
        assert_eq!(auto.next_wheel_delta(58), -45);
        pulse.attempted_at = sent - Duration::from_millis(24);
        assert_eq!(
            pulse.next_due(Duration::from_millis(75)),
            sent + Duration::from_millis(51)
        );
        assert_eq!(
            pulse.next_due(Duration::from_millis(36)),
            sent + Duration::from_millis(36)
        );
        for _ in 0..8 {
            auto.wheel_delta = auto.next_wheel_delta(4);
        }
        assert_eq!(auto.wheel_delta, -60);
        assert_eq!(auto.next_wheel_delta(240), -15);
        let short = AutomaticScroll::new(viewport());
        assert_eq!(short.wheel_delta, -30);
        assert_eq!(short.next_wheel_delta(1), -30);
    }

    #[test]
    fn cross_step_pacing_damps_alternating_feedback_but_keeps_safety_delays() {
        let mut region = viewport();
        region.width = 900;
        region.height = 750;
        let mut auto = AutomaticScroll::new(region);
        assert_eq!(auto.average_rows, 46);
        let sent = Instant::now();
        for (rows, next_average, spacing_ms) in
            [(20, 40, 62), (72, 48, 64), (20, 41, 64), (93, 54, 72)]
        {
            let mut pulse = ScrollPulse::new(sent);
            pulse.record_motion(sent + Duration::from_millis(20), rows);
            assert_eq!(
                auto.paced_cadence(&pulse, Duration::ZERO),
                Duration::from_millis(spacing_ms)
            );
            let delta = auto.paced_wheel_delta();
            assert!((-30..=-24).contains(&delta));
            auto.average_rows = auto.smoothed_rows(rows);
            assert_eq!(auto.average_rows, next_average);
            auto.wheel_delta = delta;
        }
        assert_eq!(auto.paced_wheel_delta(), -30);
        auto.average_rows = 80;
        assert_eq!(auto.paced_wheel_delta(), -24);
        assert_eq!(auto.smoothed_rows(900), 84);

        let mut pulse = ScrollPulse::new(sent);
        pulse.record_motion(sent + Duration::from_millis(20), 250);
        assert_eq!(
            auto.paced_cadence(&pulse, Duration::ZERO),
            Duration::from_millis(112)
        );
        assert_eq!(
            auto.paced_cadence(&pulse, Duration::from_millis(120)),
            Duration::from_millis(145)
        );
        pulse.record_motion(sent + Duration::from_millis(30), 1);
        assert_eq!(
            auto.paced_cadence(&pulse, Duration::ZERO),
            Duration::from_millis(335)
        );
    }
}
