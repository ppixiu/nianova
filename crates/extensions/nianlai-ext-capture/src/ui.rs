//! Standalone capture window contributions and their request lifecycle.

use std::sync::Arc;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, DisplayId, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, open_window, point, px, size,
};
use nianlai_ext_sdk::{
    ClipboardPayload, HostFileExporter, NianlaiError, Result, ScreenMonitor, ScreenPoint,
    ScreenSnapshot,
};
use nianlai_ui_sdk::{WindowSlotContext, WindowSlotFactory, prompt_save_png};
use parking_lot::Mutex;

use crate::overlay::{OverlaySession, OverlayView, display_images};
use crate::{
    CMD_CAPTURE_START, CaptureRuntime, CaptureService, EXT_CAPTURE_ID, Editor, compose_png,
};

/// Shared coordinator for the plugin's capture windows and active selection.
pub struct CaptureWindows {
    service: Arc<CaptureService>,
    state: Mutex<WindowState>,
}

#[derive(Default)]
struct WindowState {
    lifetime: RequestLifetime,
    session: Option<Arc<OverlaySession>>,
    windows: Vec<AnyWindowHandle>,
    next_export: u64,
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
pub(crate) enum ExportAction {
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
            return Err(NianlaiError::PermissionDenied("截图保存已取消".into()));
        }
        self.writer.write_export(path, bytes)
    }
}

impl CaptureWindows {
    pub fn new(service: Arc<CaptureService>) -> Arc<Self> {
        Arc::new(Self {
            service,
            state: Mutex::new(WindowState::default()),
        })
    }

    fn start(self: &Arc<Self>, context: &WindowSlotContext, cx: &mut App) -> Result<()> {
        let runtime = self
            .service
            .runtime()
            .filter(|runtime| runtime.is_active())
            .ok_or_else(|| NianlaiError::PermissionDenied("截图插件尚未启用".into()))?;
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
                if !active && let Some(handle) = windows.last() {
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
        let restore = cx
            .update(|cx| context.window_actions.hide_for_desktop_capture(cx))
            .await?;
        let captured = if self.is_opening(id, runtime) {
            let backend = Arc::clone(&runtime.screen_capture);
            cx.background_executor()
                .spawn(async move { backend.capture_desktop() })
                .await
                .map(Some)
        } else {
            Ok(None)
        };
        // Restore application windows before presenting a new topmost overlay.
        cx.update(restore).await;
        let Some(desktop) = captured? else {
            return Ok(());
        };
        if !self.is_opening(id, runtime) {
            return Ok(());
        }
        let desktop = Arc::new(desktop);
        let frames = Arc::clone(&desktop);
        let mut prepared = cx
            .background_executor()
            .spawn(async move {
                frames
                    .frames()
                    .iter()
                    .map(|frame| {
                        let monitor = frame.monitor();
                        Ok((monitor, display_images(monitor.bounds, frame.rgba())?))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await?;
        if !self.is_opening(id, runtime) {
            return Ok(());
        }
        let cursor = desktop.cursor();
        let focused = prepared
            .iter()
            .find(|(monitor, _)| crate::overlay::contains(monitor.bounds, cursor))
            .or_else(|| prepared.first())
            .map(|(monitor, _)| monitor.id);
        prepared.sort_by_key(|(monitor, _)| Some(monitor.id) == focused);
        // Resolve every destination before showing the first window.
        let displays = cx.update(|cx| {
            prepared
                .iter()
                .map(|(monitor, _)| {
                    context
                        .window_actions
                        .capture_display_id(*monitor, cx)
                        .ok_or_else(|| {
                            NianlaiError::Platform("显示器配置已更改，请重试截图".into())
                        })
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let session = Arc::new(OverlaySession::new(id, desktop, Arc::clone(runtime)));
        self.state.lock().session = Some(Arc::clone(&session));
        for ((monitor, images), display) in prepared.into_iter().zip(displays) {
            if !self.is_opening(id, runtime) {
                self.remove_session(id, cx);
                return Ok(());
            }
            let view_owner = Arc::clone(self);
            let view_session = Arc::clone(&session);
            let focus = Some(monitor.id) == focused;
            let opened = cx
                .update(|cx| {
                    open_window(
                        window_options(monitor, display, focus),
                        cx,
                        move |window, cx| {
                            cx.new(|cx| {
                                OverlayView::new(
                                    view_owner,
                                    view_session,
                                    monitor,
                                    images,
                                    window,
                                    cx,
                                )
                            })
                        },
                    )
                })
                .await;
            let (handle, _) =
                opened.map_err(|err| NianlaiError::Platform(format!("无法打开截图遮罩：{err}")))?;
            if self.is_opening(id, runtime) {
                self.state.lock().windows.push(handle);
            } else {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                self.remove_session(id, cx);
                return Ok(());
            }
        }
        cx.update(|cx| cx.refresh_windows());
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
        let handles = std::mem::take(&mut state.windows);
        drop(state);
        if let Some(session) = session {
            session.clear_preview(cx);
        }
        cx.defer(move |cx| {
            for handle in handles {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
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
            ExportResult::KeepOpen => cx.refresh_windows(),
        }
    }

    pub(crate) fn export(self: &Arc<Self>, action: ExportAction, cx: &mut App) {
        let Some(snapshot) = self.begin_selection_export() else {
            return;
        };
        let Some(session) = self.state.lock().session.clone() else {
            return;
        };
        let runtime = Arc::clone(&session.runtime);
        let owner = Arc::clone(self);
        let id = snapshot.request_id;
        cx.refresh_windows();
        cx.spawn(async move |cx| {
            let image = cx
                .background_executor()
                .spawn(async move { compose_png(&snapshot.desktop, &snapshot.editor) })
                .await;
            if !owner.is_current_selection_export(id) {
                return;
            }
            let result = match (action, image) {
                (_, Err(error)) => Err(error),
                (ExportAction::Save, Ok(image)) => {
                    let exporter = Arc::new(SelectionFileExporter {
                        owner: Arc::clone(&owner),
                        request: id,
                        writer: Arc::clone(&runtime.file_exporter),
                    });
                    cx.update(|cx| prompt_save_png(exporter, image.png_bytes, cx))
                        .await
                }
                (ExportAction::Clipboard, Ok(image)) => {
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
        Err(NianlaiError::InvalidInput("截图需要宿主窗口上下文".into()))
    }
    fn open_with_context(
        &self,
        _payload: Option<&str>,
        context: &WindowSlotContext,
        cx: &mut App,
    ) -> Result<()> {
        if self.command_id == CMD_CAPTURE_START {
            self.windows.start(context, cx)
        } else {
            Err(NianlaiError::InvalidInput("无法识别截图命令".into()))
        }
    }
    fn close_window(&self, cx: &mut App) {
        self.windows.close_overlay(None, cx);
    }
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

fn window_options(monitor: ScreenMonitor, display: DisplayId, focus: bool) -> WindowOptions {
    let scale = dpi_scale(monitor);
    let bounds = monitor.bounds;
    WindowOptions {
        kind: WindowKind::PopUp,
        titlebar: None,
        show: true,
        focus,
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
    use nianlai_ext_sdk::{
        NianlaiError, ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot,
    };

    use super::{ExportResult, RequestLifetime, point_in_desktop};
    use crate::overlay::OverlayEdit;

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
            (1, Err(NianlaiError::Platform("clipboard busy".into()))),
            (2, Ok(false)),
            (3, Err(NianlaiError::Platform("disk I/O".into()))),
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
    fn text_editor_preserves_committed_unicode() {
        let desktop = desktop();
        let mut edit = OverlayEdit::default();
        edit.set_selection(desktop.frames()[0].monitor().bounds, 1);
        assert!(edit.commit_text(ScreenPoint { x: 7, y: 9 }, "标注 ABC"));
        assert!(
            matches!(edit.editor().unwrap().annotations(), [crate::Annotation::Text { origin, value }] if *origin == ScreenPoint { x: 7, y: 9 } && value == "标注 ABC")
        );
    }
}
