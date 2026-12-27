//! Standalone capture window contributions and their request lifecycle.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::switch::Switch;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, DisplayId,
    IntoElement as _, ParentElement as _, SharedString, Styled as _, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, open_window, point,
    px, size,
};
use nianova_ext_sdk::{
    ClipboardPayload, HostFileExporter, NianovaError, Result, ScreenMonitor, ScreenPoint,
    ScreenSnapshot,
};
use nianova_ui_sdk::design::setting_row;
use nianova_ui_sdk::{
    ExtensionUiContext, SettingsPanelFactory, WindowCornerPreference, WindowSlotContext,
    WindowSlotFactory, prompt_save_png,
};
use parking_lot::Mutex;

use crate::overlay::{OverlaySession, OverlayView, display_images};
use crate::pin::{PinAnchor, PreparedPin, open_pin};
use crate::{
    CMD_CAPTURE_PIN, CMD_CAPTURE_PIN_IMAGE, CMD_CAPTURE_START, CaptureRuntime, CaptureService,
    EXT_CAPTURE_ID, Editor, SETTING_HIDE_OWN_WINDOWS_KEY, compose_png, load_image_png,
};

/// Shared coordinator for the plugin's capture windows and active selection.
pub struct CaptureWindows {
    service: Arc<CaptureService>,
    state: Mutex<WindowState>,
    pins: Mutex<PinState<AnyWindowHandle>>,
}

#[derive(Default)]
struct WindowState {
    lifetime: RequestLifetime,
    session: Option<Arc<OverlaySession>>,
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
            pins: Mutex::new(PinState::default()),
        })
    }

    fn start(self: &Arc<Self>, context: &WindowSlotContext, cx: &mut App) -> Result<()> {
        let runtime = self
            .service
            .runtime()
            .filter(|runtime| runtime.is_active())
            .ok_or_else(|| NianovaError::PermissionDenied("截图插件尚未启用".into()))?;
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
        let captured = if self.is_opening(id, runtime) {
            let backend = Arc::clone(&runtime.screen_capture);
            cx.background_executor()
                .spawn(async move { backend.capture_desktop() })
                .await
                .map(Some)
        } else {
            Ok(None)
        };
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
                            NianovaError::Platform("显示器配置已更改，请重试截图".into())
                        })
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let session = Arc::new(OverlaySession::new(
            id,
            desktop,
            Arc::clone(runtime),
            context.clone(),
        ));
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
            let (handle, _) =
                opened.map_err(|err| NianovaError::Platform(format!("无法打开截图遮罩：{err}")))?;
            if self.is_opening(id, runtime) {
                self.state.lock().windows.push(handle);
                cx.update(|cx| {
                    context
                        .window_actions
                        .show_capture_surface(handle, monitor, focus, cx)
                })
                .await?;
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
        cx.refresh_windows();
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
        cx.refresh_windows();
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
            CMD_CAPTURE_START => self.windows.close_overlay(None, cx),
            CMD_CAPTURE_PIN | CMD_CAPTURE_PIN_IMAGE => self.windows.close_pins(cx),
            _ => {}
        }
        self.windows.release_fonts_if_idle();
    }
}

/// Plugin-owned settings panel for `official.capture`.
#[derive(Default)]
pub struct CaptureSettingsPanel;

impl CaptureSettingsPanel {
    pub fn new() -> Self {
        Self
    }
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
            .into_any_element()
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
