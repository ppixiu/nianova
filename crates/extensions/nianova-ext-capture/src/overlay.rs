//! GPUI capture overlay and editor input.

use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, BorderStyle, Bounds, ContentMask, Context, DispatchPhase,
    Entity, FocusHandle, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, PathBuilder, Pixels, Point,
    Render, RenderImage, Role, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    canvas, div, fill, outline, point, px, rgb, size,
};
use image::{Frame, RgbaImage};
use nianova_ext_sdk::{
    NianovaError, Result, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot,
};
use nianova_ui_sdk::WindowSlotContext;
use nianova_ui_sdk::design::{design_tokens, ghost_button, primary_button, tonal_button};
use parking_lot::Mutex;

use crate::compose::render_annotations;
use crate::editor::{bottom_edge, from_edges, intersection, right_edge};
use crate::ui::{CaptureWindows, ExportDestination, ExportResult, dpi_scale, point_in_desktop};
use crate::{Annotation, CaptureRuntime, Editor, selection_from_drag};

const TILE_EDGE: usize = 2048;
const TOOLBAR_BASE_WIDTH: f32 = 620.0;
const TOOLBAR_ROW_HEIGHT: f32 = 34.0;
const MAX_EDIT_ANNOTATIONS: usize = 256;
const MAX_BRUSH_POINTS: usize = 8192;

pub(crate) struct OverlaySession {
    pub id: u64,
    pub desktop: Arc<ScreenSnapshot>,
    pub runtime: Arc<CaptureRuntime>,
    pub context: WindowSlotContext,
    pub edit: Mutex<OverlayEdit>,
}

impl OverlaySession {
    pub fn new(
        id: u64,
        desktop: Arc<ScreenSnapshot>,
        runtime: Arc<CaptureRuntime>,
        context: WindowSlotContext,
    ) -> Self {
        Self {
            id,
            desktop,
            runtime,
            context,
            edit: Mutex::new(OverlayEdit::default()),
        }
    }

    pub(crate) fn clear_preview(&self, cx: &mut App) {
        let images = self.edit.lock().close();
        for image in images {
            cx.drop_image(image.image, None);
        }
    }

    fn rebuild_preview(self: &Arc<Self>, cx: &mut App) {
        let mut edit = self.edit.lock();
        if edit.preview_running || edit.closed {
            return;
        }
        edit.preview_running = true;
        drop(edit);
        let session = Arc::clone(self);
        cx.spawn(async move |cx| {
            loop {
                let (revision, editor) = {
                    let edit = session.edit.lock();
                    if edit.closed {
                        break;
                    }
                    (edit.revision, edit.editor.clone())
                };
                let selection = editor.as_ref().map(Editor::selection);
                let desktop = Arc::clone(&session.desktop);
                let rendered = cx
                    .background_executor()
                    .spawn(async move {
                        let Some(editor) = editor else {
                            return Ok(Vec::new());
                        };
                        let Some(layer) = render_annotations(&desktop, &editor)? else {
                            return Ok(Vec::new());
                        };
                        let selection = editor.selection();
                        let bounds = ScreenRect {
                            x: selection.x,
                            y: selection.y,
                            ..layer.bounds
                        };
                        display_images(bounds, &layer.rgba)
                    })
                    .await;
                let stale = cx.update(|cx| {
                    let mut edit = session.edit.lock();
                    if edit.closed {
                        return false;
                    }
                    if edit.revision != revision {
                        return true;
                    }
                    edit.preview_running = false;
                    edit.preview_revision = revision;
                    edit.preview_selection = selection;
                    let replacement = match rendered {
                        Ok(images) => images,
                        Err(error) => {
                            edit.feedback = Some(format!("无法预览标注：{error}"));
                            Vec::new()
                        }
                    };
                    let old = std::mem::replace(&mut edit.preview, replacement);
                    drop(edit);
                    for image in old {
                        cx.drop_image(image.image, None);
                    }
                    cx.refresh_windows();
                    false
                });
                if !stale {
                    break;
                }
            }
        })
        .detach();
    }
}

#[derive(Clone)]
pub(crate) struct PlacedImage {
    pub bounds: ScreenRect,
    pub image: Arc<RenderImage>,
}

pub(crate) fn display_images(bounds: ScreenRect, rgba: &[u8]) -> Result<Vec<PlacedImage>> {
    let pixels = bounds.checked_capture_pixels()?;
    if rgba.len() != pixels * 4 {
        return Err(NianovaError::InvalidInput("截图像素长度错误".into()));
    }
    let (width, height) = (bounds.width as usize, bounds.height as usize);
    let mut placed = Vec::new();
    for y in (0..height).step_by(TILE_EDGE) {
        for x in (0..width).step_by(TILE_EDGE) {
            let tile_width = (width - x).min(TILE_EDGE);
            let tile_height = (height - y).min(TILE_EDGE);
            let mut bgra = Vec::with_capacity(tile_width * tile_height * 4);
            for row in y..y + tile_height {
                let start = (row * width + x) * 4;
                for pixel in rgba[start..start + tile_width * 4].as_chunks::<4>().0 {
                    bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
                }
            }
            let tile = RgbaImage::from_raw(tile_width as u32, tile_height as u32, bgra)
                .ok_or_else(|| NianovaError::Platform("无法准备截图预览".into()))?;
            placed.push(PlacedImage {
                bounds: ScreenRect {
                    x: bounds.x + x as i32,
                    y: bounds.y + y as i32,
                    width: tile_width as u32,
                    height: tile_height as u32,
                },
                image: Arc::new(RenderImage::new([Frame::new(tile)])),
            });
        }
    }
    Ok(placed)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tool {
    #[default]
    Select,
    Rect,
    Arrow,
    Brush,
    Mosaic,
    Text,
}

impl Tool {
    const EDITORS: [(Self, &'static str); 5] = [
        (Self::Rect, "矩形"),
        (Self::Arrow, "箭头"),
        (Self::Brush, "画笔"),
        (Self::Mosaic, "马赛克"),
        (Self::Text, "文字"),
    ];
}

struct Drag {
    monitor: u64,
    start: ScreenPoint,
    end: ScreenPoint,
    tool: Tool,
    brush: Vec<ScreenPoint>,
}

impl Drag {
    fn update(&mut self, end: ScreenPoint) {
        self.end = end;
        if self.tool == Tool::Brush
            && self.brush.last() != Some(&end)
            && self.brush.len() < MAX_BRUSH_POINTS
        {
            self.brush.push(end);
        }
    }

    fn annotation(&self, selection: ScreenRect) -> Option<Annotation> {
        let start = relative(self.start, selection);
        let end = relative(self.end, selection);
        let bounds = from_edges(
            i64::from(start.x.min(end.x)),
            i64::from(start.y.min(end.y)),
            i64::from(start.x.max(end.x)),
            i64::from(start.y.max(end.y)),
        );
        match self.tool {
            Tool::Rect => Some(Annotation::Rect { bounds: bounds? }),
            Tool::Mosaic => Some(Annotation::Mosaic { bounds: bounds? }),
            Tool::Arrow if start != end => Some(Annotation::Arrow { start, end }),
            Tool::Brush => Some(Annotation::Brush {
                points: self
                    .brush
                    .iter()
                    .map(|point| relative(*point, selection))
                    .collect(),
            }),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct OverlayEdit {
    editor: Option<Editor>,
    tool: Tool,
    drag: Option<Drag>,
    text_at: Option<(u64, ScreenPoint)>,
    pub(crate) toolbar_monitor: u64,
    busy: Option<u64>,
    feedback: Option<String>,
    redo_depth: usize,
    revision: u64,
    preview_revision: u64,
    preview_selection: Option<ScreenRect>,
    preview: Vec<PlacedImage>,
    preview_running: bool,
    closed: bool,
}

impl OverlayEdit {
    fn close(&mut self) -> Vec<PlacedImage> {
        self.closed = true;
        std::mem::take(&mut self.preview)
    }

    #[cfg(test)]
    pub fn editor(&self) -> Option<&Editor> {
        self.editor.as_ref()
    }

    pub fn set_selection(&mut self, selection: ScreenRect, monitor: u64) {
        self.editor = Some(Editor::new(selection));
        self.redo_depth = 0;
        self.revision += 1;
        self.toolbar_monitor = monitor;
        self.feedback = None;
    }

    fn push_annotation(&mut self, annotation: Annotation) -> bool {
        let Some(editor) = self.editor.as_mut() else {
            return false;
        };
        if editor.annotations().len() >= MAX_EDIT_ANNOTATIONS {
            self.feedback = Some("已达到标注上限，请先撤销部分标注。".into());
            return false;
        }
        editor.push(annotation);
        self.revision += 1;
        self.redo_depth = 0;
        self.feedback = None;
        true
    }

    pub fn commit_text(&mut self, origin: ScreenPoint, value: &str) -> bool {
        self.text_at = None;
        let value = value.trim();
        if value.is_empty() {
            return false;
        }
        self.push_annotation(Annotation::Text {
            origin,
            value: value.chars().take(512).collect(),
        })
    }

    // Commit remains local to the editor's monitor. Any overlay may cancel it.
    fn take_text_edit(&mut self, commit_monitor: Option<u64>) -> Option<ScreenPoint> {
        let (monitor, origin) = self.text_at?;
        if commit_monitor.is_some_and(|owner| owner != monitor) {
            return None;
        }
        self.text_at = None;
        Some(origin)
    }

    fn history(&mut self, redo: bool) -> bool {
        if self.busy.is_some() || self.drag.is_some() || self.text_at.is_some() {
            return false;
        }
        let Some(editor) = self.editor.as_mut() else {
            return false;
        };
        let edited = if redo { editor.redo() } else { editor.undo() };
        if edited {
            self.revision += 1;
            self.feedback = None;
            if redo {
                self.redo_depth = self.redo_depth.saturating_sub(1);
            } else {
                self.redo_depth += 1;
            }
        }
        edited
    }

    pub fn begin_export(&mut self, request: u64) -> Option<Editor> {
        if self.busy.is_some() || self.drag.is_some() || self.text_at.is_some() {
            return None;
        }
        let editor = self.editor.clone()?;
        self.busy = Some(request);
        self.feedback = None;
        Some(editor)
    }

    pub fn is_current_export(&self, request: u64) -> bool {
        self.busy == Some(request)
    }

    pub fn finish_export(&mut self, request: u64, result: Result<bool>) -> ExportResult {
        if !self.is_current_export(request) {
            return ExportResult::Stale;
        }
        self.busy = None;
        match result {
            Ok(true) => ExportResult::Close,
            Ok(false) => ExportResult::KeepOpen,
            Err(error) => {
                self.feedback = Some(error.to_string());
                ExportResult::KeepOpen
            }
        }
    }
}

pub(crate) fn contains(bounds: ScreenRect, pos: ScreenPoint) -> bool {
    pos.x >= bounds.x
        && pos.y >= bounds.y
        && i64::from(pos.x) < right_edge(bounds)
        && i64::from(pos.y) < bottom_edge(bounds)
}

fn relative(point: ScreenPoint, bounds: ScreenRect) -> ScreenPoint {
    ScreenPoint {
        x: point.x - bounds.x,
        y: point.y - bounds.y,
    }
}

pub(crate) struct OverlayView {
    owner: Arc<CaptureWindows>,
    session: Arc<OverlaySession>,
    monitor: ScreenMonitor,
    images: Vec<PlacedImage>,
    focus: FocusHandle,
    input: Entity<InputState>,
    _input_events: Subscription,
}

impl OverlayView {
    pub fn new(
        owner: Arc<CaptureWindows>,
        session: Arc<OverlaySession>,
        monitor: ScreenMonitor,
        images: Vec<PlacedImage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        window.set_window_title("Nianova 截图");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("输入标注文字"));
        let input_events = cx.subscribe_in(&input, window, |this, input, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                let value = input.read(cx).value();
                this.finish_text(Some(value.as_ref()), window, cx);
            }
        });
        let close_owner = Arc::clone(&owner);
        let id = session.id;
        window.on_window_should_close(cx, move |_, cx| {
            close_owner.close_overlay(Some(id), cx);
            false
        });
        cx.on_release(|view: &mut Self, cx| {
            for tile in &view.images {
                cx.drop_image(Arc::clone(&tile.image), None);
            }
        })
        .detach();
        Self {
            owner,
            session,
            monitor,
            images,
            focus,
            input,
            _input_events: input_events,
        }
    }

    fn screen_point(&self, position: Point<Pixels>) -> ScreenPoint {
        point_in_desktop(self.monitor, position.x.as_f32(), position.y.as_f32())
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let pos = self.screen_point(ev.position);
        let mut edit = self.session.edit.lock();
        if edit.busy.is_some() || edit.text_at.is_some() || !self.session.runtime.is_active() {
            return;
        }
        let selection = edit.editor.as_ref().map(Editor::selection);
        let tool = edit.tool;
        if tool == Tool::Text {
            if let Some(selection) = selection.filter(|bounds| contains(*bounds, pos)) {
                edit.text_at = Some((self.monitor.id, relative(pos, selection)));
                edit.toolbar_monitor = self.monitor.id;
                drop(edit);
                self.input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                    input.focus(window, cx);
                });
                cx.refresh_windows();
            }
            return;
        }
        if tool != Tool::Select && !selection.is_some_and(|bounds| contains(bounds, pos)) {
            return;
        }
        edit.drag = Some(Drag {
            monitor: self.monitor.id,
            start: pos,
            end: pos,
            tool,
            brush: if tool == Tool::Brush {
                vec![pos]
            } else {
                Vec::new()
            },
        });
        edit.feedback = None;
        drop(edit);
        self.focus.focus(window, cx);
        cx.refresh_windows();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let mut edit = self.session.edit.lock();
        let Some(drag) = edit
            .drag
            .as_mut()
            .filter(|drag| drag.monitor == self.monitor.id)
        else {
            return;
        };
        if event.pressed_button == Some(MouseButton::Left) {
            let pos = self.screen_point(event.position);
            if drag.end == pos {
                return;
            }
            drag.update(pos);
        } else {
            // Windows may release capture without a button-up event when another app takes it.
            edit.drag = None;
        }
        drop(edit);
        cx.refresh_windows();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if event.button != MouseButton::Left {
            return;
        }
        let mut edit = self.session.edit.lock();
        if !edit
            .drag
            .as_ref()
            .is_some_and(|drag| drag.monitor == self.monitor.id)
        {
            return;
        }
        let mut drag = edit.drag.take().expect("origin drag was just checked");
        drag.update(self.screen_point(event.position));
        let changed = if drag.tool == Tool::Select {
            if let Some(selection) =
                selection_from_drag(&self.session.desktop, drag.start, drag.end)
            {
                let toolbar_monitor = self
                    .session
                    .desktop
                    .frames()
                    .iter()
                    .find(|frame| contains(frame.monitor().bounds, drag.end))
                    .map_or(self.monitor.id, |frame| frame.monitor().id);
                edit.set_selection(selection, toolbar_monitor);
                true
            } else {
                false
            }
        } else {
            edit.editor
                .as_ref()
                .and_then(|editor| drag.annotation(editor.selection()))
                .is_some_and(|annotation| edit.push_annotation(annotation))
        };
        drop(edit);
        if changed {
            self.session.rebuild_preview(cx);
        }
        cx.refresh_windows();
    }

    fn finish_text(&mut self, value: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let mut edit = self.session.edit.lock();
        let Some(origin) = edit.take_text_edit(value.map(|_| self.monitor.id)) else {
            return;
        };
        let changed = value.is_some_and(|value| edit.commit_text(origin, value));
        drop(edit);
        self.focus.focus(window, cx);
        if changed {
            self.session.rebuild_preview(cx);
        }
        cx.refresh_windows();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let text_active = self.session.edit.lock().text_at.is_some();
        if key == "escape" {
            if text_active {
                self.finish_text(None, window, cx);
            } else {
                self.owner.close_overlay(Some(self.session.id), cx);
            }
            cx.stop_propagation();
        } else if !text_active && modifiers.control && matches!(key, "y" | "z") {
            self.history(key == "y" || modifiers.shift, cx);
            cx.stop_propagation();
        }
    }

    fn history(&mut self, redo: bool, cx: &mut Context<Self>) {
        let changed = self.session.edit.lock().history(redo);
        if changed {
            self.session.rebuild_preview(cx);
        }
        cx.refresh_windows();
    }

    fn set_tool(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        let mut edit = self.session.edit.lock();
        edit.tool = if edit.tool == tool {
            Tool::Select
        } else {
            tool
        };
        drop(edit);
        self.focus.focus(window, cx);
        cx.refresh_windows();
    }
}

impl Render for OverlayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let monitor = self.monitor;
        let edit = self.session.edit.lock();
        let editor = edit.editor.as_ref();
        let visible_selection = match edit.drag.as_ref().filter(|drag| drag.tool == Tool::Select) {
            Some(drag) => selection_from_drag(&self.session.desktop, drag.start, drag.end),
            None => editor.map(Editor::selection),
        };
        let draft = edit.drag.as_ref().zip(editor).and_then(|(drag, editor)| {
            let selection = editor.selection();
            drag.annotation(selection)
                .map(|annotation| (selection, annotation))
        });
        // Retain the latest rendered preview for the same selection while background rasterization
        // catches up, avoiding a blank flash of existing annotations after every stroke or edit.
        let preview = if editor.is_some_and(|e| !e.annotations().is_empty())
            && edit.preview_selection == editor.map(Editor::selection)
        {
            edit.preview.clone()
        } else {
            Vec::new()
        };
        let text_marker = edit
            .text_at
            .filter(|(mon, _)| *mon == monitor.id)
            .and_then(|(_, origin)| editor.map(|e| (e.selection(), origin)));
        let tool = edit.tool;
        let busy = edit.busy.is_some();
        let typing = edit.text_at.is_some();
        let feedback = edit.feedback.clone();
        let toolbar = editor
            .filter(|_| edit.toolbar_monitor == monitor.id && edit.drag.is_none())
            .map(|editor| {
                (
                    editor.selection(),
                    !editor.annotations().is_empty(),
                    edit.redo_depth > 0,
                )
            });
        drop(edit);
        let images = self.images.clone();
        let view = cx.entity().downgrade();
        let accent = cx.theme().primary;
        let drawing = canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                for image in images.iter().chain(&preview) {
                    paint_image(image, monitor, bounds, window);
                }
                if let Some((selection, ref annotation)) = draft {
                    paint_draft(selection, annotation, monitor, bounds, window);
                }
                if let Some((selection, origin)) = text_marker {
                    paint_text_marker(selection, origin, monitor, bounds, window);
                }
                paint_shade(visible_selection, monitor, bounds, accent, window);
                let motion = view.clone();
                window.on_mouse_event(move |ev, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = motion.update(cx, |this, cx| this.mouse_move(ev, cx));
                    }
                });
                window.on_mouse_event(move |ev, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = view.update(cx, |this, cx| this.mouse_up(ev, cx));
                    }
                });
            },
        )
        .size_full();

        let backdrop = div()
            .id(("capture-canvas", monitor.id))
            .absolute()
            .inset_0()
            .child(drawing)
            .cursor_crosshair()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down));
        let toolbar = toolbar.map(|(selection, undo, redo)| {
            self.toolbar(
                selection, tool, busy, typing, undo, redo, feedback, window, cx,
            )
        });
        div()
            .id(("capture-overlay", monitor.id))
            .size_full()
            .relative()
            .overflow_hidden()
            .role(Role::Group)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(backdrop)
            .children(toolbar)
    }
}

impl OverlayView {
    #[expect(
        clippy::too_many_arguments,
        reason = "only transient presentation state"
    )]
    fn toolbar(
        &self,
        selection: ScreenRect,
        tool: Tool,
        busy: bool,
        typing: bool,
        undo: bool,
        redo: bool,
        feedback: Option<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let monitor = self.monitor;
        let tokens = design_tokens(cx);
        let radius = tokens.button_radius;
        let surface = cx.theme().background;
        let border = cx.theme().border;
        let fg = cx.theme().foreground;
        let toolbar_size = window.viewport_size();
        let font_scale = (f32::from(cx.theme().font_size) / 14.0).clamp(0.85, 1.85);
        let max_width = (toolbar_size.width.as_f32() - 16.0).max(1.0);
        let ideal_width = TOOLBAR_BASE_WIDTH * font_scale;
        let width = ideal_width.min(max_width);
        let wrapped_rows = (ideal_width / width).ceil().max(1.0);
        let coords = logical_bounds(selection, monitor, point(px(0.0), px(0.0)));
        let x = (coords.center().x.as_f32() - width / 2.0)
            .clamp(8.0, (max_width - width + 8.0).max(8.0));
        let height = wrapped_rows * (TOOLBAR_ROW_HEIGHT * font_scale)
            + 12.0
            + if typing { 42.0 * font_scale } else { 0.0 }
            + if feedback.is_some() {
                28.0 * font_scale
            } else {
                0.0
            };
        let below = coords.bottom().as_f32() + 8.0;
        let limit = (toolbar_size.height.as_f32() - height - 8.0).max(8.0);
        let y = if below <= limit {
            below.max(8.0)
        } else {
            (coords.top().as_f32() - height - 8.0).clamp(8.0, limit)
        };
        let mute = busy || typing;
        let buttons = Tool::EDITORS
            .into_iter()
            .enumerate()
            .map(|(index, (candidate, label))| {
                let id = ("capture-tool", index);
                let button = if tool == candidate {
                    tonal_button(id, label, cx)
                } else {
                    ghost_button(id, label, cx)
                };
                button
                    .small()
                    .disabled(mute)
                    .on_click(cx.listener(move |this, _, win, cx| {
                        this.set_tool(candidate, win, cx);
                    }))
            })
            .collect::<Vec<_>>();
        let undo_button = ghost_button("capture-undo", "撤销", cx)
            .small()
            .disabled(mute || !undo)
            .on_click(cx.listener(|this, _, _, cx| this.history(false, cx)));
        let redo_button = ghost_button("capture-redo", "重做", cx)
            .small()
            .disabled(mute || !redo)
            .on_click(cx.listener(|this, _, _, cx| this.history(true, cx)));
        let copy = ghost_button("capture-copy", "复制", cx)
            .small()
            .disabled(mute)
            .on_click(
                cx.listener(|this, _, _, cx| this.owner.export(ExportDestination::Clipboard, cx)),
            );
        let save = primary_button("capture-save", "保存", cx)
            .small()
            .accessibility_label("保存")
            .disabled(mute)
            .on_click(cx.listener(|this, _, _, cx| this.owner.export(ExportDestination::Save, cx)));
        let pin = ghost_button("capture-pin", "贴图", cx)
            .small()
            .accessibility_label("贴图")
            .disabled(mute)
            .on_click(cx.listener(|this, _, _, cx| this.owner.pin_selection(cx)));
        let cancel = ghost_button("capture-cancel", "取消", cx).small().on_click(
            cx.listener(|this, _, _, cx| this.owner.close_overlay(Some(this.session.id), cx)),
        );
        div()
            .id(("capture-toolbar", monitor.id))
            .role(Role::Toolbar)
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(width))
            .px_1()
            .py_1()
            .block_mouse_except_scroll()
            .rounded(px(radius))
            .border_1()
            .border_color(border)
            .bg(surface)
            .text_color(fg)
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_wrap()
                    .gap(px(1.0))
                    .children(buttons)
                    .children([undo_button, redo_button, copy, save, pin, cancel]),
            )
            .when(typing, |view| {
                let confirm = primary_button("capture-confirm-text", "确定", cx)
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| {
                        let value = this.input.read(cx).value();
                        this.finish_text(Some(value.as_ref()), window, cx);
                    }));
                let cancel_text = ghost_button("capture-cancel-text", "取消", cx)
                    .small()
                    .on_click(
                        cx.listener(|this, _, window, cx| this.finish_text(None, window, cx)),
                    );
                view.child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .pt_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.input).small()),
                        )
                        .child(confirm)
                        .child(cancel_text),
                )
            })
            .when_some(feedback, |view, message| {
                view.child(div().px_2().text_sm().child(message))
            })
            .into_any_element()
    }
}

fn logical_bounds(
    bounds: ScreenRect,
    monitor: ScreenMonitor,
    origin: Point<Pixels>,
) -> Bounds<Pixels> {
    let scale = dpi_scale(monitor);
    Bounds::new(
        origin
            + point(
                px((i64::from(bounds.x) - i64::from(monitor.bounds.x)) as f32 / scale),
                px((i64::from(bounds.y) - i64::from(monitor.bounds.y)) as f32 / scale),
            ),
        size(
            px(bounds.width as f32 / scale),
            px(bounds.height as f32 / scale),
        ),
    )
}

fn paint_image(
    image: &PlacedImage,
    monitor: ScreenMonitor,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    if !contains_overlap(image.bounds, monitor.bounds) {
        return;
    }
    let destination = logical_bounds(image.bounds, monitor, bounds.origin);
    let _ = window.paint_image(
        destination,
        destination,
        Default::default(),
        Arc::clone(&image.image),
        0,
        false,
    );
}

fn contains_overlap(a: ScreenRect, b: ScreenRect) -> bool {
    intersection(a, b).is_some()
}

fn paint_shade(
    selection: Option<ScreenRect>,
    monitor: ScreenMonitor,
    bounds: Bounds<Pixels>,
    accent: Hsla,
    window: &mut Window,
) {
    let dim = Hsla {
        a: 0.48,
        ..rgb(0).into()
    };
    let Some(selection) = selection.and_then(|rect| intersection(rect, monitor.bounds)) else {
        window.paint_quad(fill(bounds, dim));
        return;
    };
    let hole = logical_bounds(selection, monitor, bounds.origin);
    let left = bounds.left();
    let right = bounds.right();
    let top = bounds.top();
    let bottom = bounds.bottom();
    for (x1, y1, x2, y2) in [
        (left, top, right, hole.top()),
        (left, hole.bottom(), right, bottom),
        (left, hole.top(), hole.left(), hole.bottom()),
        (hole.right(), hole.top(), right, hole.bottom()),
    ] {
        if x2 > x1 && y2 > y1 {
            window.paint_quad(fill(
                Bounds::new(point(x1, y1), size(x2 - x1, y2 - y1)),
                dim,
            ));
        }
    }
    window.paint_quad(outline(hole, accent, BorderStyle::Solid));
}

fn paint_draft(
    selection: ScreenRect,
    annotation: &Annotation,
    monitor: ScreenMonitor,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    let origin = logical_bounds(selection, monitor, bounds.origin).origin;
    let scale = dpi_scale(monitor);
    let to_pixel =
        |pos: ScreenPoint| origin + point(px(pos.x as f32 / scale), px(pos.y as f32 / scale));
    let color = rgb(0xe0655f);
    let clip = logical_bounds(selection, monitor, bounds.origin);
    window.with_content_mask(
        Some(ContentMask { bounds: clip }),
        |window| match annotation {
            Annotation::Rect { bounds } | Annotation::Mosaic { bounds } => {
                let top = to_pixel(ScreenPoint {
                    x: bounds.x,
                    y: bounds.y,
                });
                let area = size(
                    px(bounds.width as f32 / scale),
                    px(bounds.height as f32 / scale),
                );
                window.paint_quad(outline(Bounds::new(top, area), color, BorderStyle::Solid));
            }
            Annotation::Arrow { start, end } => {
                let (a, b) = (start.x as f32, start.y as f32);
                let (x, y) = (end.x as f32, end.y as f32);
                let dx = x - a;
                let dy = y - b;
                let length = dx.hypot(dy);
                if length > 0.0 {
                    let head = (length * 0.42).min(12.0);
                    let (ux, uy) = (dx / length * head, dy / length * head);
                    let to_f32 =
                        |px_x: f32, px_y: f32| origin + point(px(px_x / scale), px(px_y / scale));
                    let mut path = PathBuilder::stroke(px(3.0 / scale));
                    path.move_to(to_f32(a, b));
                    path.line_to(to_f32(x, y));
                    path.move_to(to_f32(x - ux - uy * 0.55, y - uy + ux * 0.55));
                    path.line_to(to_f32(x, y));
                    path.line_to(to_f32(x - ux + uy * 0.55, y - uy - ux * 0.55));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                }
            }
            Annotation::Brush { points } => {
                if let Some((first, rest)) = points.split_first() {
                    let mut path = PathBuilder::stroke(px(3.0 / scale));
                    path.move_to(to_pixel(*first));
                    for point in rest {
                        path.line_to(to_pixel(*point));
                    }
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                }
            }
            Annotation::Text { .. } => {}
        },
    );
}

fn paint_text_marker(
    selection: ScreenRect,
    text_origin: ScreenPoint,
    monitor: ScreenMonitor,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    let origin = logical_bounds(selection, monitor, bounds.origin).origin;
    let scale = dpi_scale(monitor);
    let caret_origin = origin
        + point(
            px(text_origin.x as f32 / scale),
            px(text_origin.y as f32 / scale),
        );
    let clip = logical_bounds(selection, monitor, bounds.origin);
    let caret = Bounds::new(caret_origin, size(px(2.0), px((22.0 / scale).max(14.0))));
    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
        window.paint_quad(fill(caret, rgb(0xe0655f)));
    });
}

#[cfg(test)]
mod tests {
    use super::{OverlayEdit, ScreenPoint, ScreenRect};

    #[test]
    fn another_monitor_can_cancel_but_cannot_commit_a_text_edit() {
        let mut edit = OverlayEdit::default();
        edit.set_selection(
            ScreenRect {
                x: -10,
                y: 0,
                width: 50,
                height: 30,
            },
            1,
        );
        edit.text_at = Some((1, ScreenPoint { x: 12, y: 8 }));
        assert_eq!(edit.take_text_edit(Some(2)), None);
        assert!(edit.text_at.is_some());
        assert_eq!(edit.take_text_edit(None), Some(ScreenPoint { x: 12, y: 8 }));
        assert!(edit.text_at.is_none());
        assert!(edit.editor().unwrap().annotations().is_empty());
    }
}
