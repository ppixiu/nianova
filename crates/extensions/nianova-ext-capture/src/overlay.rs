//! GPUI capture overlay and editor input.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::{IconName, icon_assets};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, Size,
    button::{Button, ButtonCustomVariant, ButtonRounded, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    separator::Separator,
    toolbar::{Toolbar, ToolbarGroup},
};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, AssetSource as _, BorderStyle,
    Bounds, ContentMask, Context, CursorStyle, DispatchPhase, ElementId, Entity, FocusHandle, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, PathBuilder, Pixels, Point,
    Render, RenderImage, Role, ScrollDelta, ScrollEvent, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, canvas, div, ease_out_quint, fill, outline, point, px, rgb,
    size,
};
use image::{Frame, RgbaImage};
use nianova_ext_sdk::{
    DetectedWindow, NianovaError, Result, ScreenMonitor, ScreenPoint, ScreenRect, ScreenSnapshot,
};
use nianova_ui_sdk::WindowSlotContext;
use nianova_ui_sdk::design::{MOTION_FAST, MOTION_INSTANT, design_tokens};
use parking_lot::Mutex;

use crate::compose::{arrow_head_size, render_annotations};
use crate::editor::{
    ANNOTATION_COLORS, MOSAIC_BLOCK_PRESETS, RectFill, STROKE_WIDTH_PRESETS, SelectionHandle,
    TEXT_SIZE_PRESETS, ToolOptions, bottom_edge, from_edges, intersection, move_selection,
    resize_selection, right_edge,
};
use crate::ui::{CaptureWindows, ExportDestination, ExportResult, dpi_scale, point_in_desktop};
use crate::{Annotation, CaptureRuntime, Editor, selection_from_drag};

mod smart_selection;

use rayon::prelude::*;
use smart_selection::{ProbeCache, detected_panes};

const TILE_EDGE: usize = 2048;
const TOOLBAR_ICON_BUTTON_SIZE: f32 = 32.0;
const TOOLBAR_OPTION_BUTTON_SIZE: f32 = 28.0;
const TOOLBAR_ICON_SIZE: f32 = 18.0;
const TOOLBAR_GROUP_GAP: f32 = 4.0;
const TOOLBAR_BAR_GAP: f32 = 6.0;
const MAX_EDIT_ANNOTATIONS: usize = 256;
const MAX_BRUSH_POINTS: usize = 8192;

icon_assets!(
    pub(crate) CaptureIconAssets,
    [
        Crop, Square, ArrowUpRight, Pencil, Grid3x3, Type, Undo2, Redo2, Copy, Save, Pin, ScanText, X,
        ChevronsDown,
    ]
);

// Exposed for unit tests verifying that every toolbar icon SVG is embedded.
#[allow(dead_code)]
pub(crate) const TOOLBAR_ICON_NAMES: [IconName; 14] = [
    IconName::Crop,
    IconName::Square,
    IconName::ArrowUpRight,
    IconName::Pencil,
    IconName::Grid3x3,
    IconName::Type,
    IconName::Undo2,
    IconName::Redo2,
    IconName::Copy,
    IconName::Save,
    IconName::Pin,
    IconName::ScanText,
    IconName::X,
    IconName::ChevronsDown,
];

pub(crate) fn capture_icon(icon_name: IconName, size_px: f32) -> Icon {
    // Load from our embedded subset so icons still render when the host registers `Assets`.
    let icon = match CaptureIconAssets.load(icon_name.path().as_ref()) {
        Ok(Some(bytes)) => Icon::default().data(&bytes),
        _ => Icon::new(icon_name),
    };
    icon.with_size(px(size_px))
}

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
        let pos = desktop.cursor();
        let hovered_window = detect_window_at(&desktop, pos);
        let edit = OverlayEdit {
            hovered_window,
            hover_pos: hovered_window.map(|_| pos),
            hover_scope: monitor_at(&desktop, pos)
                .map(|monitor| (monitor.id, frontmost_window_at(&desktop, pos))),
            hover_monitor: monitor_at(&desktop, pos).map(|monitor| monitor.id),
            ..OverlayEdit::default()
        };
        Self {
            id,
            desktop,
            runtime,
            context,
            edit: Mutex::new(edit),
        }
    }

    pub(crate) fn long_capture_target_window(&self, region: ScreenRect) -> u64 {
        let center = ScreenPoint {
            x: region.x.saturating_add((region.width / 2) as i32),
            y: region.y.saturating_add((region.height / 2) as i32),
        };
        let Some(window) = self
            .desktop
            .windows()
            .iter()
            .find(|window| intersection(window.bounds, region).is_some())
        else {
            return 0;
        };
        // The snapshot is in z-order. A partial hit could be an overlapping window
        // above the center target, so require the topmost intersecting root to cover all of it.
        if frontmost_window_at(&self.desktop, center) == Some(*window)
            && intersection(window.bounds, region) == Some(region)
        {
            window.id
        } else {
            0
        }
    }

    pub(crate) fn set_long_capture_pending(&self, pending: bool, feedback: Option<String>) {
        let mut edit = self.edit.lock();
        if !edit.closed {
            edit.preparing = pending;
            edit.feedback = feedback;
        }
    }

    pub(crate) fn clear_preview(&self, cx: &mut App) {
        let images = self.edit.lock().close();
        for image in images {
            cx.drop_image(image.image, None);
        }
    }

    fn rebuild_preview(self: &Arc<Self>, owner: &Arc<CaptureWindows>, cx: &mut App) {
        let owner = Arc::clone(owner);
        let mut edit = self.edit.lock();
        if edit.preview_running || edit.closed {
            return;
        }
        edit.preview_running = true;
        drop(edit);
        let session = Arc::clone(self);
        let guard = crate::ui::FontRenderGuard::new(&owner);
        cx.spawn(async move |cx| {
            let _guard = guard;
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
                            if !edit.preparing {
                                edit.feedback = Some(format!("无法预览标注：{error}"));
                            }
                            Vec::new()
                        }
                    };
                    let old = std::mem::replace(&mut edit.preview, replacement);
                    drop(edit);
                    for image in old {
                        cx.drop_image(image.image, None);
                    }
                    owner.refresh_overlays(cx);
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
    let columns = width.div_ceil(TILE_EDGE);
    let make_tile = |index: usize| {
        let y = (index / columns) * TILE_EDGE;
        let x = (index % columns) * TILE_EDGE;
        let tile_width = (width - x).min(TILE_EDGE);
        let tile_height = (height - y).min(TILE_EDGE);
        let stride = tile_width * 4;
        let mut bgra = vec![0; stride * tile_height];
        let convert = |(row, output): (usize, &mut [u8])| {
            let start = ((y + row) * width + x) * 4;
            rgba_to_bgra(&rgba[start..start + stride], output);
        };
        if stride * tile_height >= 512 * 1024 {
            bgra.par_chunks_mut(stride)
                .with_min_len(16)
                .enumerate()
                .for_each(convert);
        } else {
            bgra.chunks_exact_mut(stride).enumerate().for_each(convert);
        }
        let tile = RgbaImage::from_raw(tile_width as u32, tile_height as u32, bgra)
            .ok_or_else(|| NianovaError::Platform("无法准备截图预览".into()))?;
        Ok(PlacedImage {
            bounds: ScreenRect {
                x: bounds.x + x as i32,
                y: bounds.y + y as i32,
                width: tile_width as u32,
                height: tile_height as u32,
            },
            image: Arc::new(RenderImage::new([Frame::new(tile)])),
        })
    };
    let tiles = 0..columns * height.div_ceil(TILE_EDGE);
    if tiles.len() > 1 && pixels >= 512 * 1024 {
        tiles.into_par_iter().map(make_tile).collect()
    } else {
        tiles.map(make_tile).collect()
    }
}

fn rgba_to_bgra(source: &[u8], output: &mut [u8]) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let processed = if source.len() >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
        // SAFETY: SSSE3 is available and both slices cover all complete blocks.
        unsafe { shuffle_bgra(source, output) }
    } else {
        0
    };
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let processed = 0;

    for (source, output) in source[processed..]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(output[processed..].as_chunks_mut::<4>().0)
    {
        *output = [source[2], source[1], source[0], source[3]];
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn shuffle_bgra(source: &[u8], output: &mut [u8]) -> usize {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let mask = _mm_setr_epi8(2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15);
    for (source, output) in source
        .as_chunks::<16>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<16>().0)
    {
        // SAFETY: These blocks have 16 readable and writable bytes, respectively.
        unsafe {
            let rgba = _mm_loadu_si128(source.as_ptr().cast());
            _mm_storeu_si128(output.as_mut_ptr().cast(), _mm_shuffle_epi8(rgba, mask));
        }
    }
    source.len() / 16 * 16
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Tool {
    #[default]
    Select,
    Rect,
    Arrow,
    Brush,
    Mosaic,
    Text,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DragKind {
    NewSelection {
        candidate: Option<ScreenRect>,
        dragging: bool,
    },
    ResizeSelection {
        initial: ScreenRect,
        handle: SelectionHandle,
    },
    MoveSelection {
        initial: ScreenRect,
    },
    Annotate {
        tool: Tool,
        brush: Vec<ScreenPoint>,
        options: ToolOptions,
    },
}

pub(crate) struct Drag {
    pub(crate) kind: DragKind,
    monitor: u64,
    start: ScreenPoint,
    end: ScreenPoint,
}

impl Drag {
    fn update(&mut self, end: ScreenPoint, dpi: u32) {
        self.end = end;
        match &mut self.kind {
            DragKind::NewSelection { dragging, .. } if !*dragging => {
                let threshold = drag_threshold_px(dpi) as u32;
                *dragging = self.start.x.abs_diff(end.x) >= threshold
                    || self.start.y.abs_diff(end.y) >= threshold;
            }
            DragKind::Annotate {
                tool: Tool::Brush,
                brush,
                ..
            } if brush.last() != Some(&end) && brush.len() < MAX_BRUSH_POINTS => {
                brush.push(end);
            }
            _ => {}
        }
    }

    fn annotation(&self, selection: ScreenRect) -> Option<Annotation> {
        let DragKind::Annotate {
            tool,
            brush,
            options,
        } = &self.kind
        else {
            return None;
        };
        let start = relative(self.start, selection);
        let end = relative(self.end, selection);
        let bounds = from_edges(
            i64::from(start.x.min(end.x)),
            i64::from(start.y.min(end.y)),
            i64::from(start.x.max(end.x)),
            i64::from(start.y.max(end.y)),
        );
        match tool {
            Tool::Rect => Some(Annotation::Rect {
                bounds: bounds?,
                color: options.color,
                stroke_width: options.stroke_width,
                fill: options.rect_fill,
            }),
            Tool::Mosaic => Some(Annotation::Mosaic {
                bounds: bounds?,
                block_size: options.mosaic_block,
            }),
            Tool::Arrow if start != end => Some(Annotation::Arrow {
                start,
                end,
                color: options.color,
                stroke_width: options.stroke_width,
            }),
            Tool::Brush => Some(Annotation::Brush {
                points: brush
                    .iter()
                    .map(|point| relative(*point, selection))
                    .collect(),
                color: options.color,
                stroke_width: options.stroke_width,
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
    hovered_window: Option<ScreenRect>,
    hover_monitor: Option<u64>,
    hover_pos: Option<ScreenPoint>,
    hover_level: usize,
    hover_scope: Option<(u64, Option<DetectedWindow>)>,
    manual_hover: Option<ScreenRect>,
    probes: ProbeCache,
    window_regions: HashMap<u64, Vec<ScreenRect>>,
    text_at: Option<(u64, ScreenPoint)>,
    pub(crate) options: ToolOptions,
    pub(crate) toolbar_monitor: u64,
    busy: Option<u64>,
    preparing: bool,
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
    fn hover_candidates(&mut self, desktop: &ScreenSnapshot) -> Vec<ScreenRect> {
        let Some(pos) = self.hover_pos else {
            self.hover_scope = None;
            self.manual_hover = None;
            return Vec::new();
        };
        let Some(monitor) = monitor_at(desktop, pos) else {
            self.hover_scope = None;
            self.manual_hover = None;
            return Vec::new();
        };
        let window = frontmost_window_at(desktop, pos);
        let scope = Some((monitor.id, window));
        if self.hover_scope != scope {
            self.hover_scope = scope;
            self.manual_hover = None;
        }
        let mut candidates = hover_candidates_at(desktop, &self.window_regions, pos);
        let Some(window) = window else {
            self.hover_level = 0;
            return candidates;
        };
        let preferred = if self.window_regions.contains_key(&window.id) {
            candidates
                .iter()
                .copied()
                .take_while(|&bounds| bounds != window.bounds)
                .find(|&bounds| substantial_pane(bounds, window.bounds))
        } else {
            let (mut panes, preferred) =
                detected_panes(&self.probes, window, monitor.id, monitor.dpi, pos);
            panes.extend(candidates);
            candidates = panes;
            preferred
        };
        let manual = self.manual_hover.filter(|&bounds| contains(bounds, pos));
        if let Some(bounds) = manual
            && !candidates.contains(&bounds)
        {
            let area = |rect: ScreenRect| u64::from(rect.width) * u64::from(rect.height);
            let index = candidates
                .iter()
                .position(|&candidate| candidate == window.bounds || area(candidate) > area(bounds))
                .unwrap_or(candidates.len());
            candidates.insert(index, bounds);
        }
        self.manual_hover = manual;
        self.hover_level = manual
            .or(preferred)
            .and_then(|bounds| candidates.iter().position(|&candidate| candidate == bounds))
            .or_else(|| {
                candidates
                    .iter()
                    .position(|&bounds| bounds == window.bounds)
            })
            .unwrap_or(0);
        candidates
    }

    fn resolve_hover(&mut self, candidates: &[ScreenRect], level: usize) -> bool {
        let previous = self.hovered_window;
        let resolved = resolve_hover_rect(candidates, level);
        self.hover_level = resolved.map_or(0, |(_, level)| level);
        self.hovered_window = resolved.map(|(rect, _)| rect);
        self.manual_hover = self.hovered_window;
        self.hovered_window != previous
    }

    fn update_hover(&mut self, desktop: &ScreenSnapshot) -> bool {
        let previous = self.hovered_window;
        let scope = self.hover_scope;
        let had_manual_level = self.manual_hover.is_some();
        let candidates = self.hover_candidates(desktop);
        if !had_manual_level
            && scope == self.hover_scope
            && let (Some(bounds), Some(pos), Some((_, Some(window)))) =
                (previous, self.hover_pos, scope)
            && bounds != window.bounds
            && !contains(bounds, pos)
            && let Some(monitor) = monitor_at(desktop, pos)
            && bounds != monitor.bounds
            && within_hover_margin(bounds, pos, monitor.dpi)
        {
            return false;
        }
        self.hovered_window = candidates.get(self.hover_level).copied();
        self.hovered_window != previous
    }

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
        self.hovered_window = None;
        self.hover_monitor = None;
        self.hover_pos = None;
        self.hover_scope = None;
        self.manual_hover = None;
        self.hover_level = 0;
        self.redo_depth = 0;
        self.revision += 1;
        self.toolbar_monitor = monitor;
        self.feedback = None;
    }

    pub fn update_selection(&mut self, selection: ScreenRect, monitor: u64) {
        if let Some(editor) = self.editor.as_mut() {
            editor.update_selection(selection);
            self.revision += 1;
            self.toolbar_monitor = monitor;
            self.feedback = None;
        }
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
            color: self.options.color,
            font_size: self.options.font_size,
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
        if self.preparing || self.busy.is_some() || self.drag.is_some() || self.text_at.is_some() {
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
        if self.preparing || self.busy.is_some() || self.drag.is_some() || self.text_at.is_some() {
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

fn within_hover_margin(bounds: ScreenRect, point: ScreenPoint, dpi: u32) -> bool {
    let margin = i64::from(drag_threshold_px(dpi));
    i64::from(point.x) >= i64::from(bounds.x) - margin
        && i64::from(point.y) >= i64::from(bounds.y) - margin
        && i64::from(point.x) < right_edge(bounds) + margin
        && i64::from(point.y) < bottom_edge(bounds) + margin
}

fn monitor_at(desktop: &ScreenSnapshot, pos: ScreenPoint) -> Option<ScreenMonitor> {
    desktop
        .frames()
        .iter()
        .map(|frame| frame.monitor())
        .find(|monitor| contains(monitor.bounds, pos))
}

pub(crate) fn frontmost_window_at(
    desktop: &ScreenSnapshot,
    pos: ScreenPoint,
) -> Option<DetectedWindow> {
    desktop
        .windows()
        .iter()
        .copied()
        .find(|win| contains(win.bounds, pos))
}

fn nearby_rects(a: ScreenRect, b: ScreenRect) -> bool {
    a.x.abs_diff(b.x) <= 4
        && a.y.abs_diff(b.y) <= 4
        && right_edge(a).abs_diff(right_edge(b)) <= 4
        && bottom_edge(a).abs_diff(bottom_edge(b)) <= 4
}

fn substantial_pane(region: ScreenRect, window: ScreenRect) -> bool {
    let area = u64::from(region.width) * u64::from(region.height);
    let window_area = u64::from(window.width) * u64::from(window.height);
    region.width >= window.width.div_ceil(4)
        && region.height >= window.height.div_ceil(4)
        && area >= window_area.div_ceil(8)
}

pub(crate) fn hover_candidates_at(
    desktop: &ScreenSnapshot,
    window_regions: &HashMap<u64, Vec<ScreenRect>>,
    pos: ScreenPoint,
) -> Vec<ScreenRect> {
    let Some(monitor) = monitor_at(desktop, pos) else {
        return Vec::new();
    };
    let Some(win) = frontmost_window_at(desktop, pos) else {
        return vec![monitor.bounds];
    };
    let mut hits: Vec<_> = window_regions
        .get(&win.id)
        .into_iter()
        .flatten()
        .filter_map(|&region| intersection(win.bounds, region))
        .filter(|&region| contains(region, pos) && !nearby_rects(region, win.bounds))
        .collect();
    hits.sort_unstable_by_key(|r| {
        (
            u64::from(r.width) * u64::from(r.height),
            r.x,
            r.y,
            r.width,
            r.height,
        )
    });
    let mut candidates = Vec::new();
    for hit in hits {
        if !candidates.iter().any(|&region| nearby_rects(region, hit)) {
            candidates.push(hit);
        }
    }
    candidates.push(win.bounds);
    if monitor.bounds != win.bounds {
        candidates.push(monitor.bounds);
    }
    candidates
}

pub(crate) fn resolve_hover_rect(
    candidates: &[ScreenRect],
    level: usize,
) -> Option<(ScreenRect, usize)> {
    let level = level.min(candidates.len().checked_sub(1)?);
    Some((candidates[level], level))
}

pub(crate) fn detect_window_at(desktop: &ScreenSnapshot, pos: ScreenPoint) -> Option<ScreenRect> {
    let monitor = monitor_at(desktop, pos)?;
    Some(frontmost_window_at(desktop, pos).map_or(monitor.bounds, |win| win.bounds))
}

pub(crate) fn drag_threshold_px(dpi: u32) -> i32 {
    (4.0 * dpi as f32 / 96.0).round().max(4.0) as i32
}

fn relative(point: ScreenPoint, bounds: ScreenRect) -> ScreenPoint {
    ScreenPoint {
        x: point.x.saturating_sub(bounds.x),
        y: point.y.saturating_sub(bounds.y),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionHit {
    Handle(SelectionHandle),
    Interior,
}

pub(crate) fn hit_test_selection(
    selection: ScreenRect,
    pos: ScreenPoint,
    dpi: u32,
) -> Option<SelectionHit> {
    let radius = 8.0 * (f64::from(dpi.max(1)) / 96.0);
    let (left, top) = (f64::from(selection.x), f64::from(selection.y));
    let (right, bottom) = (
        left + f64::from(selection.width),
        top + f64::from(selection.height),
    );
    let (mid_x, mid_y) = ((left + right) * 0.5, (top + bottom) * 0.5);
    let (px, py) = (f64::from(pos.x), f64::from(pos.y));
    let near = |x: f64, y: f64| {
        let dx = px - x;
        let dy = py - y;
        dx * dx + dy * dy <= radius * radius
    };
    for (cx, cy, handle) in [
        (left, top, SelectionHandle::TopLeft),
        (right, top, SelectionHandle::TopRight),
        (left, bottom, SelectionHandle::BottomLeft),
        (right, bottom, SelectionHandle::BottomRight),
    ] {
        if near(cx, cy) {
            return Some(SelectionHit::Handle(handle));
        }
    }
    for (cx, cy, handle) in [
        (mid_x, top, SelectionHandle::Top),
        (mid_x, bottom, SelectionHandle::Bottom),
        (left, mid_y, SelectionHandle::Left),
        (right, mid_y, SelectionHandle::Right),
    ] {
        if near(cx, cy) {
            return Some(SelectionHit::Handle(handle));
        }
    }
    if px >= left - radius && px <= right + radius {
        if (py - top).abs() <= radius {
            return Some(SelectionHit::Handle(SelectionHandle::Top));
        }
        if (py - bottom).abs() <= radius {
            return Some(SelectionHit::Handle(SelectionHandle::Bottom));
        }
    }
    if py >= top - radius && py <= bottom + radius {
        if (px - left).abs() <= radius {
            return Some(SelectionHit::Handle(SelectionHandle::Left));
        }
        if (px - right).abs() <= radius {
            return Some(SelectionHit::Handle(SelectionHandle::Right));
        }
    }
    contains(selection, pos).then_some(SelectionHit::Interior)
}

fn handle_cursor(handle: SelectionHandle) -> CursorStyle {
    match handle {
        SelectionHandle::TopLeft | SelectionHandle::BottomRight => {
            CursorStyle::ResizeUpLeftDownRight
        }
        SelectionHandle::TopRight | SelectionHandle::BottomLeft => {
            CursorStyle::ResizeUpRightDownLeft
        }
        SelectionHandle::Top | SelectionHandle::Bottom => CursorStyle::ResizeUpDown,
        SelectionHandle::Left | SelectionHandle::Right => CursorStyle::ResizeLeftRight,
    }
}

fn selection_hit_cursor(hit: SelectionHit) -> CursorStyle {
    match hit {
        SelectionHit::Handle(handle) => handle_cursor(handle),
        SelectionHit::Interior => CursorStyle::OpenHand,
    }
}

fn idle_cursor(
    tool: Tool,
    selection: Option<ScreenRect>,
    pos: ScreenPoint,
    dpi: u32,
) -> CursorStyle {
    match tool {
        Tool::Select => selection
            .and_then(|bounds| hit_test_selection(bounds, pos, dpi))
            .map_or(CursorStyle::Crosshair, selection_hit_cursor),
        Tool::Text if selection.is_some_and(|bounds| contains(bounds, pos)) => CursorStyle::IBeam,
        _ => CursorStyle::Crosshair,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ToolbarPlacement {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub inside_selection: bool,
    pub above_selection: bool,
}

pub(crate) fn compute_toolbar_placement(
    selection_logical: Bounds<Pixels>,
    viewport: gpui_kit::Size<Pixels>,
    toolbar_width: f32,
    toolbar_height: f32,
) -> ToolbarPlacement {
    let margin = 8.0_f32;
    let gap = 8.0_f32;
    let viewport_width = viewport.width.as_f32();
    let viewport_height = viewport.height.as_f32();
    let width = toolbar_width.min((viewport_width - margin * 2.0).max(1.0));
    let x = (selection_logical.center().x.as_f32() - width / 2.0)
        .clamp(margin, (viewport_width - width - margin).max(margin));

    let below = selection_logical.bottom().as_f32() + gap;
    let above = selection_logical.top().as_f32() - toolbar_height - gap;
    let (y, above_selection) =
        if below + toolbar_height <= viewport_height - margin && below >= margin {
            (below, false)
        } else if above >= margin && above + toolbar_height <= viewport_height - margin {
            (above, true)
        } else {
            (
                (selection_logical.bottom().as_f32().min(viewport_height) - toolbar_height - gap)
                    .clamp(
                        margin,
                        (viewport_height - toolbar_height - margin).max(margin),
                    ),
                false,
            )
        };

    let overlap_left = x.max(selection_logical.left().as_f32());
    let overlap_right = (x + width).min(selection_logical.right().as_f32());
    let overlap_top = y.max(selection_logical.top().as_f32());
    let overlap_bottom = (y + toolbar_height).min(selection_logical.bottom().as_f32());
    let inside_selection = overlap_right > overlap_left && overlap_bottom > overlap_top;

    ToolbarPlacement {
        x,
        y,
        width,
        height: toolbar_height,
        inside_selection,
        above_selection,
    }
}

fn toolbar_rem_scale(cx: &App) -> f32 {
    (f32::from(cx.theme().font_size) / 16.0).clamp(0.75, 2.0)
}

/// Estimates the content-driven toolbar bounds for placement clamping and
/// overlap checks. The toolbar surface itself shrink-wraps its widest row.
pub(crate) fn estimate_toolbar_dimensions(
    tool: Tool,
    typing: bool,
    has_feedback: bool,
    rem_scale: f32,
) -> (f32, f32) {
    let icon_btn = TOOLBAR_ICON_BUTTON_SIZE * rem_scale;
    let dot_btn = TOOLBAR_OPTION_BUTTON_SIZE * rem_scale;
    let group_gap = TOOLBAR_GROUP_GAP * rem_scale;
    let bar_gap = TOOLBAR_BAR_GAP * rem_scale;
    let sep_w = 1.0;

    // 14 icon buttons across 3 groups (6 + 2 + 6 -> 5 + 1 + 5 inner gaps), 2 separators,
    // 4 inter-group gaps and Toolbar horizontal padding (2 * 6*rs).
    let main_bar_width =
        14.0 * icon_btn + 11.0 * group_gap + 2.0 * sep_w + 4.0 * bar_gap + 12.0 * rem_scale;

    // Text option buttons: 15px per CJK glyph + 16px padding + 6px metric slack.
    let text_btn = |chars: f32| (15.0 * chars + 22.0) * rem_scale;
    let context_bar_width = match tool {
        Tool::Select => 0.0,
        Tool::Rect => {
            (3.0 * text_btn(2.0) + 4.0 * dot_btn + 6.0 * dot_btn + 2.0 * sep_w)
                + 14.0 * group_gap
                + 12.0 * rem_scale
        }
        Tool::Arrow | Tool::Brush => {
            (4.0 * dot_btn + 6.0 * dot_btn + sep_w) + 10.0 * group_gap + 12.0 * rem_scale
        }
        Tool::Mosaic => 3.0 * text_btn(1.0) + 2.0 * group_gap + 12.0 * rem_scale,
        Tool::Text => {
            (3.0 * text_btn(1.0) + text_btn(2.0) + 6.0 * dot_btn + sep_w)
                + 10.0 * group_gap
                + 12.0 * rem_scale
        }
    };

    // input_row uses min_w(300*rs) plus its own px(8*rs) horizontal padding.
    let input_row_width = if typing { 316.0 * rem_scale } else { 0.0 };
    let content_width = main_bar_width.max(context_bar_width).max(input_row_width);
    let width = content_width + 8.0 * rem_scale + 2.0;

    // Outer vertical padding (2 * 4*rs) + 1px top/bottom borders, main row 40*rs.
    let mut height = 40.0 * rem_scale + 8.0 * rem_scale + 2.0;
    if tool != Tool::Select {
        // context_bar row (28*rs content + 4*rs top padding) + 1px separator.
        height += 32.0 * rem_scale + 1.0;
    }
    if typing {
        // input_row (32*rs controls + 4*rs top padding).
        height += 36.0 * rem_scale;
    }
    if has_feedback {
        height += 24.0 * rem_scale;
    }
    (width, height)
}

pub(crate) fn should_show_toolbar(drag_kind: Option<&DragKind>, inside_selection: bool) -> bool {
    match drag_kind {
        None
        | Some(DragKind::NewSelection {
            dragging: false, ..
        }) => true,
        Some(
            DragKind::NewSelection { dragging: true, .. }
            | DragKind::ResizeSelection { .. }
            | DragKind::MoveSelection { .. },
        ) => false,
        Some(DragKind::Annotate { .. }) => !inside_selection,
    }
}

struct ToolbarState {
    tool: Tool,
    options: ToolOptions,
    busy: bool,
    typing: bool,
    undo: bool,
    redo: bool,
    feedback: Option<String>,
}

pub(crate) struct OverlayView {
    owner: Arc<CaptureWindows>,
    session: Arc<OverlaySession>,
    monitor: ScreenMonitor,
    images: Vec<PlacedImage>,
    focus: FocusHandle,
    input: Option<Entity<InputState>>,
    first_paint: Option<(std::time::Instant, bool, Arc<std::sync::atomic::AtomicBool>)>,
    hover_cursor: CursorStyle,
    displayed_hover: Option<(Option<DetectedWindow>, ScreenRect)>,
    toolbar_appear_gen: u64,
    toolbar_was_shown: bool,
    context_bar_anim_gen: u64,
    typing_anim_gen: u64,
    size_badge_anim_gen: u64,
    badge_was_visible: bool,
    _input_events: Option<Subscription>,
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
        let close_owner = Arc::clone(&owner);
        let id = session.id;
        window.on_window_should_close(cx, move |_, cx| {
            close_owner.close_overlay(Some(id), cx);
            false
        });
        cx.on_release(|view: &mut Self, cx| {
            tracing::debug!(
                request = view.session.id,
                tiles = view.images.len(),
                "capture overlay images released"
            );
            for tile in view.images.drain(..) {
                cx.drop_image(tile.image, None);
            }
        })
        .detach();
        Self {
            owner,
            session,
            monitor,
            images,
            focus,
            input: None,
            first_paint: None,
            hover_cursor: CursorStyle::Crosshair,
            displayed_hover: None,
            toolbar_appear_gen: 0,
            toolbar_was_shown: false,
            context_bar_anim_gen: 0,
            typing_anim_gen: 0,
            size_badge_anim_gen: 0,
            badge_was_visible: false,
            _input_events: None,
        }
    }

    pub(crate) fn surface_shown(
        &mut self,
        start: std::time::Instant,
        focused: bool,
        cx: &mut Context<Self>,
    ) {
        self.first_paint = Some((
            start,
            focused,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ));
        cx.notify();
    }

    fn probe_after_paint(&self, cursor: ScreenPoint, cx: &mut Context<Self>) {
        let mut edit = self.session.edit.lock();
        if edit.closed
            || edit.preparing
            || edit.drag.is_some()
            || edit.editor.is_some()
            || !self.session.runtime.is_active()
        {
            return;
        }
        let in_monitor = contains(self.monitor.bounds, cursor);
        if !in_monitor && edit.hover_monitor != Some(self.monitor.id) {
            return;
        }
        edit.hover_monitor = in_monitor.then_some(self.monitor.id);
        edit.hover_pos = in_monitor.then_some(cursor);
        let redraw = edit.update_hover(&self.session.desktop);
        drop(edit);
        if redraw {
            self.owner.refresh_overlays(cx);
        }
        if in_monitor {
            self.session
                .ensure_window_regions_probed(&self.owner, cursor, cx);
        }
    }

    fn text_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some(input) = &self.input {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("输入标注文字"));
        self._input_events =
            Some(
                cx.subscribe_in(&input, window, |this, input, ev, window, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        let value = input.read(cx).value();
                        this.finish_text(Some(value.as_ref()), window, cx);
                    }
                }),
            );
        self.input = Some(input.clone());
        input
    }

    fn screen_point(&self, position: Point<Pixels>) -> ScreenPoint {
        point_in_desktop(self.monitor, position.x.as_f32(), position.y.as_f32())
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let pos = self.screen_point(ev.position);
        let mut edit = self.session.edit.lock();
        if edit.preparing
            || edit.busy.is_some()
            || edit.text_at.is_some()
            || !self.session.runtime.is_active()
        {
            return;
        }
        let selection = edit.editor.as_ref().map(Editor::selection);
        let tool = edit.tool;
        if tool == Tool::Text {
            if let Some(selection) = selection.filter(|bounds| contains(*bounds, pos)) {
                edit.text_at = Some((self.monitor.id, relative(pos, selection)));
                self.typing_anim_gen = self.typing_anim_gen.wrapping_add(1);
                edit.toolbar_monitor = self.monitor.id;
                drop(edit);
                self.text_input(window, cx).update(cx, |input, cx| {
                    input.set_value("", window, cx);
                    input.focus(window, cx);
                });
                self.notify_overlays(window, cx);
            }
            return;
        }

        let kind = if tool == Tool::Select {
            match selection.and_then(|bounds| hit_test_selection(bounds, pos, self.monitor.dpi)) {
                Some(SelectionHit::Handle(handle)) => {
                    self.hover_cursor = handle_cursor(handle);
                    DragKind::ResizeSelection {
                        initial: selection.expect("selection hit implies a selection"),
                        handle,
                    }
                }
                Some(SelectionHit::Interior) => {
                    self.hover_cursor = CursorStyle::ClosedHand;
                    DragKind::MoveSelection {
                        initial: selection.expect("selection hit implies a selection"),
                    }
                }
                None => {
                    self.hover_cursor = CursorStyle::Crosshair;
                    let candidate = if selection.is_none() {
                        let root = frontmost_window_at(&self.session.desktop, pos);
                        let scope = Some((self.monitor.id, root));
                        let can_commit = |bounds| {
                            contains(bounds, pos)
                                || (edit.manual_hover.is_none()
                                    && within_hover_margin(bounds, pos, self.monitor.dpi))
                        };
                        let displayed = self
                            .displayed_hover
                            .filter(|&(displayed_root, bounds)| {
                                displayed_root == root && can_commit(bounds)
                            })
                            .map(|(_, bounds)| bounds);
                        let current = edit
                            .hovered_window
                            .filter(|&bounds| edit.hover_scope == scope && can_commit(bounds));
                        edit.hover_pos = Some(pos);
                        edit.hover_monitor = Some(self.monitor.id);
                        displayed.or(current).or_else(|| {
                            edit.update_hover(&self.session.desktop);
                            edit.hovered_window
                        })
                    } else {
                        None
                    };
                    DragKind::NewSelection {
                        candidate,
                        dragging: false,
                    }
                }
            }
        } else {
            if !selection.is_some_and(|bounds| contains(bounds, pos)) {
                return;
            }
            self.hover_cursor = CursorStyle::Crosshair;
            let brush = if tool == Tool::Brush {
                vec![pos]
            } else {
                Vec::new()
            };
            DragKind::Annotate {
                tool,
                brush,
                options: edit.options,
            }
        };
        if !matches!(kind, DragKind::NewSelection { .. }) {
            edit.feedback = None;
        }
        edit.drag = Some(Drag {
            monitor: self.monitor.id,
            start: pos,
            end: pos,
            kind,
        });
        drop(edit);
        self.focus.focus(window, cx);
        self.notify_overlays(window, cx);
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let pos = self.screen_point(event.position);
        let mut next_cursor = None;
        let mut redraw_overlays = false;
        let mut probe = false;
        {
            let mut edit = self.session.edit.lock();
            if let Some(drag) = edit
                .drag
                .as_mut()
                .filter(|drag| drag.monitor == self.monitor.id)
            {
                if event.pressed_button == Some(MouseButton::Left) {
                    if drag.end != pos {
                        drag.update(pos, self.monitor.dpi);
                        redraw_overlays = !matches!(
                            drag.kind,
                            DragKind::NewSelection {
                                dragging: false,
                                ..
                            }
                        );
                    }
                    next_cursor = Some(match &drag.kind {
                        DragKind::MoveSelection { .. } => CursorStyle::ClosedHand,
                        DragKind::ResizeSelection { handle, .. } => handle_cursor(*handle),
                        DragKind::NewSelection { .. } | DragKind::Annotate { .. } => {
                            CursorStyle::Crosshair
                        }
                    });
                } else {
                    // Windows may release capture without a button-up event when another app takes it.
                    edit.drag = None;
                    redraw_overlays = true;
                }
            }
            if next_cursor.is_none() {
                let selection = edit.editor.as_ref().map(Editor::selection);
                next_cursor = Some(idle_cursor(edit.tool, selection, pos, self.monitor.dpi));
            }
            if edit.drag.is_none() && edit.editor.is_none() {
                if contains(self.monitor.bounds, pos) {
                    edit.hover_monitor = Some(self.monitor.id);
                    edit.hover_pos = Some(pos);
                    redraw_overlays |= edit.update_hover(&self.session.desktop);
                    probe = true;
                } else if edit.hover_monitor == Some(self.monitor.id) {
                    edit.hover_monitor = None;
                    edit.hover_pos = None;
                    redraw_overlays |= edit.update_hover(&self.session.desktop);
                }
            }
        }
        if probe {
            self.session
                .ensure_window_regions_probed(&self.owner, pos, cx);
        }
        let mut cursor_changed = false;
        if let Some(cursor) = next_cursor.filter(|cursor| *cursor != self.hover_cursor) {
            self.hover_cursor = cursor;
            cursor_changed = true;
        }
        if redraw_overlays {
            self.notify_overlays(window, cx);
        } else if cursor_changed {
            window.refresh();
            cx.notify();
        }
    }

    fn mouse_exit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut edit = self.session.edit.lock();
        // An exit can arrive after the next overlay has already handled the pointer.
        if edit.hover_monitor != Some(self.monitor.id) {
            return;
        }
        edit.hover_monitor = None;
        edit.hover_pos = None;
        let was_hovering = edit.update_hover(&self.session.desktop);
        let redraw = edit.drag.is_none() && edit.editor.is_none() && was_hovering;
        drop(edit);
        if redraw {
            self.notify_overlays(window, cx);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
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
        drag.update(self.screen_point(event.position), self.monitor.dpi);
        let pos = drag.end;
        let changed = match &drag.kind {
            DragKind::NewSelection {
                candidate,
                dragging,
            } => {
                let (selection, anchor) = if *dragging {
                    (
                        selection_from_drag(&self.session.desktop, drag.start, pos),
                        pos,
                    )
                } else {
                    (*candidate, drag.start)
                };
                if let Some(selection) = selection {
                    let toolbar_monitor = monitor_at(&self.session.desktop, anchor)
                        .map_or(self.monitor.id, |monitor| monitor.id);
                    edit.set_selection(selection, toolbar_monitor);
                    true
                } else {
                    false
                }
            }
            DragKind::ResizeSelection { initial, handle } => {
                resize_selection(&self.session.desktop, *initial, *handle, pos).is_some_and(
                    |selection| {
                        edit.update_selection(selection, self.monitor.id);
                        true
                    },
                )
            }
            DragKind::MoveSelection { initial } => {
                let dx = pos.x.saturating_sub(drag.start.x);
                let dy = pos.y.saturating_sub(drag.start.y);
                move_selection(&self.session.desktop, *initial, dx, dy).is_some_and(|selection| {
                    edit.update_selection(selection, self.monitor.id);
                    true
                })
            }
            DragKind::Annotate { .. } => edit
                .editor
                .as_ref()
                .and_then(|editor| drag.annotation(editor.selection()))
                .is_some_and(|annotation| edit.push_annotation(annotation)),
        };
        if edit.editor.is_none() {
            let monitor = monitor_at(&self.session.desktop, pos);
            edit.hover_monitor = monitor.map(|monitor| monitor.id);
            edit.hover_pos = monitor.map(|_| pos);
            edit.update_hover(&self.session.desktop);
        }
        let selection = edit.editor.as_ref().map(Editor::selection);
        let cursor = idle_cursor(edit.tool, selection, pos, self.monitor.dpi);
        self.hover_cursor = cursor;
        drop(edit);
        if changed {
            self.session.rebuild_preview(&self.owner, cx);
        }
        self.notify_overlays(window, cx);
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
            self.session.rebuild_preview(&self.owner, cx);
        }
        self.notify_overlays(window, cx);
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
        } else if key == "tab" && !text_active {
            self.switch_hover_level(!modifiers.shift, window, cx);
        } else if !text_active && modifiers.control && matches!(key, "y" | "z") {
            self.history(key == "y" || modifiers.shift, window, cx);
            cx.stop_propagation();
        }
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let dy = match event.delta {
            ScrollDelta::Lines(delta) | ScrollDelta::Pages(delta) => delta.y,
            ScrollDelta::Pixels(delta) => delta.y.as_f32(),
        };
        match dy.partial_cmp(&0.0) {
            Some(std::cmp::Ordering::Greater) => self.switch_hover_level(true, window, cx),
            Some(std::cmp::Ordering::Less) => self.switch_hover_level(false, window, cx),
            Some(std::cmp::Ordering::Equal) | None => {}
        }
    }

    fn switch_hover_level(&self, outward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut edit = self.session.edit.lock();
        if edit.closed || edit.drag.is_some() || edit.editor.is_some() {
            return;
        }
        let candidates = edit.hover_candidates(&self.session.desktop);
        if candidates.is_empty() {
            return;
        }
        let level = if outward {
            edit.hover_level.saturating_add(1)
        } else {
            edit.hover_level.saturating_sub(1)
        };
        let changed = edit.resolve_hover(&candidates, level);
        drop(edit);
        if changed {
            self.notify_overlays(window, cx);
        }
        cx.stop_propagation();
    }

    fn history(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.session.edit.lock().history(redo);
        if changed {
            self.session.rebuild_preview(&self.owner, cx);
        }
        self.notify_overlays(window, cx);
    }

    fn set_tool(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        let mut edit = self.session.edit.lock();
        if edit.preparing {
            return;
        }
        let next_tool = if edit.tool == tool {
            Tool::Select
        } else {
            tool
        };
        if next_tool != edit.tool && next_tool != Tool::Select {
            self.context_bar_anim_gen = self.context_bar_anim_gen.wrapping_add(1);
        }
        edit.tool = next_tool;
        self.hover_cursor = CursorStyle::Crosshair;
        drop(edit);
        self.focus.focus(window, cx);
        self.notify_overlays(window, cx);
    }

    fn update_options(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut ToolOptions),
    ) {
        {
            let mut edit = self.session.edit.lock();
            if edit.preparing {
                return;
            }
            update(&mut edit.options);
        }
        self.notify_overlays(window, cx);
    }

    fn start_long_capture(&self, window: &mut Window, cx: &mut Context<Self>) {
        let selection = {
            let edit = self.session.edit.lock();
            if edit.preparing
                || edit.closed
                || edit.busy.is_some()
                || edit.drag.is_some()
                || edit.text_at.is_some()
            {
                return;
            }
            edit.editor.as_ref().map(Editor::selection)
        };
        let Some(selection) = selection else {
            return;
        };
        let monitor = self
            .session
            .desktop
            .frames()
            .iter()
            .map(|frame| frame.monitor())
            .find(|monitor| intersection(selection, monitor.bounds) == Some(selection));
        if let Some(monitor) = monitor {
            self.owner
                .start_long_capture(&self.session, monitor, selection, cx);
        } else {
            self.session.edit.lock().feedback =
                Some("长截图仅支持单个显示器内的选区，请调整选区范围".into());
            self.notify_overlays(window, cx);
        }
    }

    fn notify_overlays(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.refresh();
        cx.notify();
        self.owner
            .refresh_other_overlays(window.window_handle(), cx);
    }
}

impl Render for OverlayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let monitor = self.monitor;
        let edit = self.session.edit.lock();
        let editor = edit.editor.as_ref();
        let is_dragging_new_selection = matches!(
            edit.drag.as_ref().map(|drag| &drag.kind),
            Some(DragKind::NewSelection { dragging: true, .. })
        );
        let visible_selection = match edit.drag.as_ref().map(|drag| &drag.kind) {
            Some(DragKind::NewSelection { dragging: true, .. }) => edit
                .drag
                .as_ref()
                .and_then(|drag| selection_from_drag(&self.session.desktop, drag.start, drag.end)),
            Some(DragKind::NewSelection {
                candidate,
                dragging: false,
            }) => candidate.or_else(|| editor.map(Editor::selection)),
            Some(DragKind::ResizeSelection { initial, handle }) => edit
                .drag
                .as_ref()
                .and_then(|drag| {
                    resize_selection(&self.session.desktop, *initial, *handle, drag.end)
                })
                .or_else(|| editor.map(Editor::selection)),
            Some(DragKind::MoveSelection { initial }) => edit.drag.as_ref().and_then(|drag| {
                move_selection(
                    &self.session.desktop,
                    *initial,
                    drag.end.x.saturating_sub(drag.start.x),
                    drag.end.y.saturating_sub(drag.start.y),
                )
            }),
            _ => editor.map(Editor::selection).or(edit.hovered_window),
        };
        self.displayed_hover = edit
            .hover_scope
            .filter(|(id, _)| *id == monitor.id && editor.is_none() && edit.drag.is_none())
            .zip(visible_selection)
            .map(|((_, root), bounds)| (root, bounds));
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
        let options = edit.options;
        let text_marker = edit
            .text_at
            .filter(|(mon, _)| *mon == monitor.id)
            .and_then(|(_, origin)| editor.map(|e| (e.selection(), origin)));
        let tool = edit.tool;
        let typing = edit.text_at.is_some();
        let show_handles =
            editor.is_some() && tool == Tool::Select && !typing && !is_dragging_new_selection;
        let badge_monitor = visible_selection.and_then(|selection| {
            let top_left = ScreenPoint {
                x: selection.x,
                y: selection.y,
            };
            self.session
                .desktop
                .frames()
                .iter()
                .find(|frame| contains(frame.monitor().bounds, top_left))
                .or_else(|| {
                    self.session
                        .desktop
                        .frames()
                        .iter()
                        .find(|frame| contains_overlap(frame.monitor().bounds, selection))
                })
                .map(|frame| frame.monitor().id)
        });

        let viewport = window.viewport_size();
        let toolbar = editor
            .filter(|_| edit.toolbar_monitor == monitor.id)
            .and_then(|editor| {
                let (toolbar_width, toolbar_height) = estimate_toolbar_dimensions(
                    tool,
                    typing,
                    edit.feedback.is_some(),
                    toolbar_rem_scale(cx),
                );
                let selection_logical =
                    logical_bounds(editor.selection(), monitor, point(px(0.0), px(0.0)));
                let placement = compute_toolbar_placement(
                    selection_logical,
                    viewport,
                    toolbar_width,
                    toolbar_height,
                );
                should_show_toolbar(
                    edit.drag.as_ref().map(|drag| &drag.kind),
                    placement.inside_selection,
                )
                .then(|| {
                    (
                        ToolbarState {
                            tool,
                            options,
                            busy: edit.preparing || edit.busy.is_some(),
                            typing,
                            undo: !editor.annotations().is_empty(),
                            redo: edit.redo_depth > 0,
                            feedback: edit.feedback.clone(),
                        },
                        placement,
                    )
                })
            });
        drop(edit);

        // Bump reveal generations only on hidden -> visible transitions so per-frame
        // drag updates and option tweaks never restart entrance animations.
        let toolbar_shown = toolbar.is_some();
        if toolbar_shown && !self.toolbar_was_shown {
            self.toolbar_appear_gen = self.toolbar_appear_gen.wrapping_add(1);
        }
        self.toolbar_was_shown = toolbar_shown;

        let badge_selection = visible_selection.filter(|selection| {
            badge_monitor == Some(monitor.id) && contains_overlap(*selection, monitor.bounds)
        });
        let badge_shown = badge_selection.is_some();
        if badge_shown && !self.badge_was_visible {
            self.size_badge_anim_gen = self.size_badge_anim_gen.wrapping_add(1);
        }
        self.badge_was_visible = badge_shown;

        let images = self.images.clone();
        let view = cx.entity().downgrade();
        let accent = cx.theme().primary;
        let surface = cx.theme().popover;
        let pending_paint = self.first_paint.clone();
        let request = self.session.id;
        let drawing = canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let mut frozen_painted = !images.is_empty();
                for image in &images {
                    frozen_painted &= paint_image(image, monitor, bounds, window);
                }
                for image in &preview {
                    paint_image(image, monitor, bounds, window);
                }
                if let Some((selection, ref annotation)) = draft {
                    paint_draft(selection, annotation, monitor, bounds, accent, window);
                }
                if let Some((selection, origin)) = text_marker {
                    paint_text_marker(selection, origin, options, monitor, bounds, window);
                }
                paint_shade(visible_selection, monitor, bounds, accent, window);
                if show_handles && let Some(selection) = visible_selection {
                    paint_selection_handles(selection, monitor, bounds, surface, accent, window);
                }
                if let Some((start, focused, recorded)) = &pending_paint
                    && frozen_painted
                    && !recorded.swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    tracing::debug!(
                        request,
                        focused,
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "capture overlay painted"
                    );
                    let handle = window.window_handle();
                    let view = view.clone();
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            // Refresh GPUI's cached mouse position from the platform before
                            // probing, including when the cursor moved while this screen opened.
                            window.bounds_changed(cx);
                            let mouse = window.mouse_position();
                            let cursor =
                                point_in_desktop(monitor, mouse.x.as_f32(), mouse.y.as_f32());
                            let _ = view.update(cx, |this, cx| this.probe_after_paint(cursor, cx));
                        });
                    });
                }
                let motion = view.clone();
                window.on_mouse_event(move |ev, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = motion.update(cx, |this, cx| this.mouse_move(ev, window, cx));
                    }
                });
                let exit = view.clone();
                window.on_mouse_event(move |_: &MouseExitEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = exit.update(cx, |this, cx| this.mouse_exit(window, cx));
                    }
                });
                window.on_mouse_event(move |ev, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = view.update(cx, |this, cx| this.mouse_up(ev, window, cx));
                    }
                });
            },
        )
        .size_full();

        let size_badge = badge_selection.map(|selection| self.size_badge(selection, cx));
        let backdrop = div()
            .id(("capture-canvas", monitor.id))
            .absolute()
            .inset_0()
            .child(drawing)
            .cursor(self.hover_cursor)
            .children(size_badge)
            .on_scroll(cx.listener(Self::scroll_wheel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down));
        let toolbar = toolbar.map(|(state, placement)| self.toolbar(state, placement, cx));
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

fn tool_icon_button(
    id: impl Into<ElementId>,
    icon_name: IconName,
    tooltip: &str,
    selected: bool,
    cx: &App,
) -> Button {
    let rem_scale = toolbar_rem_scale(cx);
    let button_size = TOOLBAR_ICON_BUTTON_SIZE * rem_scale;
    option_button(id, selected, cx)
        .w(px(button_size))
        .h(px(button_size))
        .p_0()
        // Custom child keeps the exact icon size; Button::icon overrides it by Size.
        .child(capture_icon(icon_name, TOOLBAR_ICON_SIZE * rem_scale))
        .tooltip(tooltip)
        .accessibility_label(tooltip)
}

fn option_button(id: impl Into<ElementId>, selected: bool, cx: &App) -> Button {
    let tokens = design_tokens(cx);
    let radius = ButtonRounded::Size(px(tokens.button_radius));
    if selected {
        let theme = cx.theme();
        let variant = ButtonCustomVariant::new(cx)
            .color(theme.primary)
            .foreground(theme.accent_foreground)
            .hover(theme.secondary_hover)
            .active(theme.secondary_active);
        Button::new(id).custom(variant).rounded(radius)
    } else {
        Button::new(id).ghost().rounded(radius)
    }
}

fn swatch_hsla([r, g, b]: [u8; 3]) -> Hsla {
    rgb((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)).into()
}

impl OverlayView {
    fn size_badge(&self, selection: ScreenRect, cx: &App) -> impl IntoElement {
        let tokens = design_tokens(cx);
        let theme = cx.theme();
        let label = format!("{} × {}", selection.width, selection.height);
        let width = (label.chars().count() as f32 * 8.0 + 18.0).max(68.0);
        let height = 22.0;
        let viewport = window_viewport_logical(self.monitor);
        let coords = logical_bounds(selection, self.monitor, point(px(0.0), px(0.0)));
        let x = coords
            .left()
            .as_f32()
            .clamp(2.0, (viewport.0 - width - 2.0).max(2.0));
        let above_y = coords.top().as_f32() - height - 6.0;
        let y = if above_y >= 2.0 {
            above_y
        } else {
            (coords.top().as_f32() + 6.0).min((viewport.1 - height - 2.0).max(2.0))
        };
        div()
            .id(("capture-size-badge", self.monitor.id))
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(width))
            .h(px(height))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(tokens.chip_radius))
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.foreground)
            .text_xs()
            .child(label)
            .with_animation(
                format!(
                    "capture-size-badge-anim-{}-{}",
                    self.monitor.id, self.size_badge_anim_gen
                ),
                Animation::new(MOTION_INSTANT).with_easing(ease_out_quint()),
                |el, delta| el.opacity(delta),
            )
    }

    fn toolbar(
        &self,
        state: ToolbarState,
        placement: ToolbarPlacement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let monitor = self.monitor;
        let tokens = design_tokens(cx);
        let radius = tokens.input_radius;
        let (surface, border, fg, muted_fg) = {
            let theme = cx.theme();
            (
                theme.popover,
                theme.border,
                theme.foreground,
                theme.muted_foreground,
            )
        };
        let mute = state.busy || state.typing;
        let rem_scale = toolbar_rem_scale(cx);
        let group_gap = TOOLBAR_GROUP_GAP * rem_scale;

        let tool_specs = [
            (Tool::Select, IconName::Crop, "调整选区"),
            (Tool::Rect, IconName::Square, "矩形"),
            (Tool::Arrow, IconName::ArrowUpRight, "箭头"),
            (Tool::Brush, IconName::Pencil, "画笔"),
            (Tool::Mosaic, IconName::Grid3x3, "马赛克"),
            (Tool::Text, IconName::Type, "文字"),
        ];
        let mut tools_group = ToolbarGroup::new(("capture-tools", monitor.id))
            .label("标注工具")
            .with_size(Size::Medium)
            .gap(px(group_gap));
        for (index, (candidate, icon_name, label)) in tool_specs.into_iter().enumerate() {
            let button = tool_icon_button(
                ("capture-tool", index),
                icon_name,
                label,
                state.tool == candidate,
                cx,
            )
            .disabled(mute)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_tool(candidate, window, cx);
            }));
            tools_group = tools_group.content(button);
        }

        let mut history_group = ToolbarGroup::new(("capture-history", monitor.id))
            .label("历史记录")
            .with_size(Size::Medium)
            .gap(px(group_gap));
        let undo_button =
            tool_icon_button("capture-undo", IconName::Undo2, "撤销 (Ctrl+Z)", false, cx)
                .disabled(mute || !state.undo)
                .on_click(cx.listener(|this, _, window, cx| this.history(false, window, cx)));
        let redo_button =
            tool_icon_button("capture-redo", IconName::Redo2, "重做 (Ctrl+Y)", false, cx)
                .disabled(mute || !state.redo)
                .on_click(cx.listener(|this, _, window, cx| this.history(true, window, cx)));
        history_group = history_group.content(undo_button).content(redo_button);

        let pin_button = tool_icon_button(
            "capture-pin",
            IconName::Pin,
            "贴图到桌面 (Alt+P)",
            false,
            cx,
        )
        .disabled(mute)
        .on_click(cx.listener(|this, _, _, cx| this.owner.pin_selection(cx)));
        let ocr_button = tool_icon_button(
            "capture-ocr",
            IconName::ScanText,
            "识别文字 (OCR)",
            false,
            cx,
        )
        .disabled(mute)
        .on_click(cx.listener(|this, _, _, cx| this.owner.ocr_selection(cx)));
        let long_capture_button = tool_icon_button(
            "capture-long",
            IconName::ChevronsDown,
            "长截图（滚动截屏）",
            false,
            cx,
        )
        .disabled(mute)
        .on_click(cx.listener(|this, _, window, cx| this.start_long_capture(window, cx)));
        let save_btn_size = TOOLBAR_ICON_BUTTON_SIZE * rem_scale;
        let save_button = Button::new("capture-save")
            .primary()
            .rounded(ButtonRounded::Size(px(tokens.button_radius)))
            .w(px(save_btn_size))
            .h(px(save_btn_size))
            .p_0()
            .child(capture_icon(IconName::Save, TOOLBAR_ICON_SIZE * rem_scale))
            .tooltip("保存为 PNG")
            .accessibility_label("保存")
            .disabled(mute)
            .on_click(cx.listener(|this, _, _, cx| {
                this.owner.export(ExportDestination::Save, cx);
            }));
        let copy_button =
            tool_icon_button("capture-copy", IconName::Copy, "复制到剪贴板", false, cx)
                .disabled(mute)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.owner.export(ExportDestination::Clipboard, cx);
                }));
        let cancel_button =
            tool_icon_button("capture-cancel", IconName::X, "取消 (Esc)", false, cx).on_click(
                cx.listener(|this, _, _, cx| {
                    this.owner.close_overlay(Some(this.session.id), cx);
                }),
            );
        let actions_group = ToolbarGroup::new(("capture-actions", monitor.id))
            .label("导出操作")
            .with_size(Size::Medium)
            .gap(px(group_gap))
            .content(long_capture_button)
            .content(pin_button)
            .content(ocr_button)
            .content(save_button)
            .content(copy_button)
            .content(cancel_button);

        let main_bar = Toolbar::new(("capture-main-toolbar", monitor.id))
            .with_size(Size::Medium)
            .px(px(6.0 * rem_scale))
            .py(px(4.0 * rem_scale))
            .gap(px(TOOLBAR_BAR_GAP * rem_scale))
            .min_h(px(0.0))
            .justify_center()
            .content(tools_group)
            .content(
                Separator::vertical()
                    .w(px(1.0))
                    .h(px(20.0 * rem_scale))
                    .into_any_element(),
            )
            .content(history_group)
            .content(
                Separator::vertical()
                    .w(px(1.0))
                    .h(px(20.0 * rem_scale))
                    .into_any_element(),
            )
            .content(actions_group)
            .into_any_element();

        let context_bar = self.context_bar(state.tool, state.options, mute, cx);
        let input_row = self.input.as_ref().filter(|_| state.typing).map(|input| {
            let confirm = Button::new("capture-confirm-text")
                .primary()
                .rounded(ButtonRounded::Size(px(tokens.button_radius)))
                .h(px(32.0 * rem_scale))
                .px(px(12.0 * rem_scale))
                .label("确定")
                .tooltip("确认标注文字")
                .accessibility_label("确认标注文字")
                .on_click(cx.listener(|this, _, window, cx| {
                    if let Some(input) = &this.input {
                        let value = input.read(cx).value();
                        this.finish_text(Some(value.as_ref()), window, cx);
                    }
                }));
            let cancel_text = Button::new("capture-cancel-text")
                .ghost()
                .rounded(ButtonRounded::Size(px(tokens.button_radius)))
                .h(px(32.0 * rem_scale))
                .px(px(12.0 * rem_scale))
                .label("取消")
                .tooltip("取消文字输入")
                .accessibility_label("取消文字输入")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.finish_text(None, window, cx);
                }));
            div()
                .w_full()
                .min_w(px(300.0 * rem_scale))
                .flex()
                .gap(px(8.0 * rem_scale))
                .items_center()
                .px(px(8.0 * rem_scale))
                .pt(px(4.0 * rem_scale))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(input).h(px(32.0 * rem_scale))),
                )
                .child(confirm)
                .child(cancel_text)
                .with_animation(
                    format!(
                        "capture-input-row-anim-{}-{}",
                        self.monitor.id, self.typing_anim_gen
                    ),
                    Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                    |el, delta| el.opacity(delta),
                )
                .into_any_element()
        });
        let feedback_row = state.feedback.map(|message| {
            div()
                .w_full()
                .px(px(8.0 * rem_scale))
                .pt(px(4.0 * rem_scale))
                .text_xs()
                .text_color(muted_fg)
                .child(message)
                .with_animation(
                    format!("capture-feedback-row-anim-{}", self.monitor.id),
                    Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                    |el, delta| el.opacity(delta),
                )
                .into_any_element()
        });

        let hsep = || {
            Separator::horizontal()
                .w_full()
                .h(px(1.0))
                .into_any_element()
        };
        let mut children = Vec::new();
        if placement.above_selection {
            if let Some(context_bar) = context_bar {
                children.push(context_bar);
                children.push(hsep());
            }
            if let Some(input_row) = input_row {
                children.push(input_row);
            }
            if let Some(feedback_row) = feedback_row {
                children.push(feedback_row);
            }
            children.push(main_bar);
        } else {
            children.push(main_bar);
            if let Some(context_bar) = context_bar {
                children.push(hsep());
                children.push(context_bar);
            }
            if let Some(input_row) = input_row {
                children.push(input_row);
            }
            if let Some(feedback_row) = feedback_row {
                children.push(feedback_row);
            }
        }

        let above_selection = placement.above_selection;
        div()
            .id(("capture-toolbar", monitor.id))
            .role(Role::Group)
            .absolute()
            .left(px(placement.x))
            .top(px(placement.y))
            .max_w(px(placement.width))
            .flex()
            .flex_col()
            .items_center()
            .px(px(4.0 * rem_scale))
            .py(px(4.0 * rem_scale))
            .block_mouse_except_scroll()
            .rounded(px(radius))
            .border_1()
            .border_color(border)
            .bg(surface)
            .text_color(fg)
            .shadow_lg()
            .children(children)
            .with_animation(
                format!(
                    "capture-toolbar-appear-{}-{}",
                    self.monitor.id, self.toolbar_appear_gen
                ),
                Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                move |el, delta| {
                    let mt = if above_selection {
                        (delta - 1.0) * 4.0
                    } else {
                        (1.0 - delta) * 4.0
                    };
                    el.mt(px(mt)).opacity(delta)
                },
            )
            .into_any_element()
    }

    fn context_bar(
        &self,
        tool: Tool,
        options: ToolOptions,
        mute: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if tool == Tool::Select {
            return None;
        }
        let rem_scale = toolbar_rem_scale(cx);
        let option_btn_size = TOOLBAR_OPTION_BUTTON_SIZE * rem_scale;
        let context_sep = || {
            Separator::vertical()
                .w(px(1.0))
                .h(px(20.0 * rem_scale))
                .into_any_element()
        };
        let (primary, border_color, foreground) = {
            let theme = cx.theme();
            (theme.primary, theme.border, theme.foreground)
        };
        let mut items: Vec<AnyElement> = Vec::new();
        if tool == Tool::Rect {
            let fills = [
                (RectFill::Outline, "描边"),
                (RectFill::Translucent, "高亮"),
                (RectFill::Solid, "实心"),
            ];
            for (index, (fill_mode, label)) in fills.into_iter().enumerate() {
                let button = option_button(
                    ("capture-rect-fill", index),
                    options.rect_fill == fill_mode,
                    cx,
                )
                .small()
                .h(px(option_btn_size))
                .px(px(8.0 * rem_scale))
                .label(label)
                .tooltip(label)
                .accessibility_label(label)
                .disabled(mute)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.update_options(window, cx, |options| options.rect_fill = fill_mode);
                }));
                items.push(button.into_any_element());
            }
            items.push(context_sep());
        }

        if matches!(tool, Tool::Rect | Tool::Arrow | Tool::Brush) {
            for (index, (label, width)) in STROKE_WIDTH_PRESETS.iter().enumerate() {
                let width = *width;
                let selected = options.stroke_width == width;
                let dot_px = (6.0 + f32::from(width) * 0.9) * rem_scale;
                let dot_color = if selected {
                    primary
                } else {
                    Hsla {
                        a: 0.78,
                        ..foreground
                    }
                };
                let tooltip = format!("粗细：{label} ({width}px)");
                let button = option_button(("capture-stroke", index), selected, cx)
                    .w(px(option_btn_size))
                    .h(px(option_btn_size))
                    .p_0()
                    .tooltip(tooltip.clone())
                    .accessibility_label(tooltip)
                    .disabled(mute)
                    .child(
                        div()
                            .w(px(dot_px))
                            .h(px(dot_px))
                            .rounded(px(dot_px / 2.0))
                            .bg(dot_color)
                            .border_1()
                            .border_color(if selected { primary } else { border_color }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.update_options(window, cx, |options| options.stroke_width = width);
                    }));
                items.push(button.into_any_element());
            }
        }

        if tool == Tool::Mosaic {
            for (index, (label, block_size)) in MOSAIC_BLOCK_PRESETS.iter().enumerate() {
                let block_size = *block_size;
                let tooltip = format!("马赛克粒度：{label} ({block_size}px)");
                let button = option_button(
                    ("capture-mosaic-size", index),
                    options.mosaic_block == block_size,
                    cx,
                )
                .small()
                .h(px(option_btn_size))
                .px(px(8.0 * rem_scale))
                .label(*label)
                .tooltip(tooltip.clone())
                .accessibility_label(tooltip)
                .disabled(mute)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.update_options(window, cx, |options| options.mosaic_block = block_size);
                }));
                items.push(button.into_any_element());
            }
        }

        if tool == Tool::Text {
            for (index, (label, font_size)) in TEXT_SIZE_PRESETS.iter().enumerate() {
                let font_size = *font_size;
                let button = option_button(
                    ("capture-text-size", index),
                    options.font_size == font_size,
                    cx,
                )
                .small()
                .h(px(option_btn_size))
                .px(px(8.0 * rem_scale))
                .label(*label)
                .tooltip(format!("字号：{label}"))
                .accessibility_label(format!("字号{label}"))
                .disabled(mute)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.update_options(window, cx, |options| options.font_size = font_size);
                }));
                items.push(button.into_any_element());
            }
        }

        if matches!(tool, Tool::Rect | Tool::Arrow | Tool::Brush | Tool::Text) {
            items.push(context_sep());
            for (index, (label, color)) in ANNOTATION_COLORS.iter().enumerate() {
                let color = *color;
                let selected = options.color == color;
                let is_mono = color == [0xff, 0xff, 0xff] || color == [0x18, 0x18, 0x1b];
                let outline = if selected {
                    primary
                } else if is_mono {
                    border_color
                } else {
                    Hsla {
                        a: 0.5,
                        ..border_color
                    }
                };
                let swatch_px = 16.0 * rem_scale;
                let button = option_button(("capture-color", index), selected, cx)
                    .w(px(option_btn_size))
                    .h(px(option_btn_size))
                    .p_0()
                    .tooltip(format!("颜色：{label}"))
                    .accessibility_label(format!("颜色{label}"))
                    .disabled(mute)
                    .child(
                        div()
                            .w(px(swatch_px))
                            .h(px(swatch_px))
                            .rounded(px(swatch_px / 2.0))
                            .bg(swatch_hsla(color))
                            .border_1()
                            .border_color(outline),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.update_options(window, cx, |options| options.color = color);
                    }));
                items.push(button.into_any_element());
            }
        }

        Some(
            div()
                .flex()
                .items_center()
                .justify_center()
                .flex_wrap()
                .gap(px(TOOLBAR_GROUP_GAP * rem_scale))
                .px(px(6.0 * rem_scale))
                .pt(px(4.0 * rem_scale))
                .children(items)
                .with_animation(
                    format!(
                        "capture-context-bar-anim-{}-{}",
                        self.monitor.id, self.context_bar_anim_gen
                    ),
                    Animation::new(MOTION_FAST).with_easing(ease_out_quint()),
                    |el, delta| el.opacity(delta),
                )
                .into_any_element(),
        )
    }
}

fn window_viewport_logical(monitor: ScreenMonitor) -> (f32, f32) {
    let scale = dpi_scale(monitor).max(0.01);
    (
        monitor.bounds.width as f32 / scale,
        monitor.bounds.height as f32 / scale,
    )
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
) -> bool {
    if !contains_overlap(image.bounds, monitor.bounds) {
        return false;
    }
    let destination = logical_bounds(image.bounds, monitor, bounds.origin);
    window
        .paint_image(
            destination,
            destination,
            Default::default(),
            Arc::clone(&image.image),
            0,
            false,
        )
        .is_ok()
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

fn paint_selection_handles(
    selection: ScreenRect,
    monitor: ScreenMonitor,
    bounds: Bounds<Pixels>,
    surface: Hsla,
    accent: Hsla,
    window: &mut Window,
) {
    // Only draw handles whose selection rect overlaps this monitor's canvas.
    if !contains_overlap(selection, monitor.bounds) {
        return;
    }
    let area = logical_bounds(selection, monitor, bounds.origin);
    let (left, right) = (area.left(), area.right());
    let (top, bottom) = (area.top(), area.bottom());
    let (center_x, center_y) = (area.center().x, area.center().y);
    for (x, y) in [
        (left, top),
        (center_x, top),
        (right, top),
        (right, center_y),
        (right, bottom),
        (center_x, bottom),
        (left, bottom),
        (left, center_y),
    ] {
        let outer = Bounds::new(point(x - px(4.5), y - px(4.5)), size(px(9.0), px(9.0)));
        window.paint_quad(fill(outer, accent).corner_radii(px(4.5)));
        let inner = Bounds::new(point(x - px(3.25), y - px(3.25)), size(px(6.5), px(6.5)));
        window.paint_quad(fill(inner, surface).corner_radii(px(3.25)));
    }
}

fn paint_draft(
    selection: ScreenRect,
    annotation: &Annotation,
    monitor: ScreenMonitor,
    bounds: Bounds<Pixels>,
    accent: Hsla,
    window: &mut Window,
) {
    let origin = logical_bounds(selection, monitor, bounds.origin).origin;
    let scale = dpi_scale(monitor);
    let to_pixel =
        |pos: ScreenPoint| origin + point(px(pos.x as f32 / scale), px(pos.y as f32 / scale));
    let clip = logical_bounds(selection, monitor, bounds.origin);
    window.with_content_mask(
        Some(ContentMask { bounds: clip }),
        |window| match annotation {
            Annotation::Rect {
                bounds,
                color,
                stroke_width,
                fill: rect_fill,
            } => {
                let top_left = to_pixel(ScreenPoint {
                    x: bounds.x,
                    y: bounds.y,
                });
                let area = Bounds::new(
                    top_left,
                    size(
                        px(bounds.width as f32 / scale),
                        px(bounds.height as f32 / scale),
                    ),
                );
                let color = swatch_hsla(*color);
                match rect_fill {
                    RectFill::Outline => {}
                    RectFill::Translucent => {
                        window.paint_quad(fill(area, Hsla { a: 0.28, ..color }));
                    }
                    RectFill::Solid => {
                        window.paint_quad(fill(area, color));
                        return;
                    }
                }
                let line_width = px((f32::from((*stroke_width).max(1)) / scale).max(1.0));
                let mut path = PathBuilder::stroke(line_width);
                path.move_to(point(area.left(), area.top()));
                path.line_to(point(area.right(), area.top()));
                path.line_to(point(area.right(), area.bottom()));
                path.line_to(point(area.left(), area.bottom()));
                path.close();
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            }
            Annotation::Mosaic { bounds, .. } => {
                let top_left = to_pixel(ScreenPoint {
                    x: bounds.x,
                    y: bounds.y,
                });
                let area = Bounds::new(
                    top_left,
                    size(
                        px(bounds.width as f32 / scale),
                        px(bounds.height as f32 / scale),
                    ),
                );
                let white: Hsla = rgb(0xffffff).into();
                window.paint_quad(outline(area, white, BorderStyle::Solid).border_widths(px(2.5)));
                let mut path = PathBuilder::stroke(px(1.5)).dash_array(&[px(6.0), px(4.0)]);
                path.move_to(point(area.left(), area.top()));
                path.line_to(point(area.right(), area.top()));
                path.line_to(point(area.right(), area.bottom()));
                path.line_to(point(area.left(), area.bottom()));
                path.close();
                if let Ok(path) = path.build() {
                    window.paint_path(path, accent);
                }
            }
            Annotation::Arrow {
                start,
                end,
                color,
                stroke_width,
            } => {
                let (a, b) = (start.x as f32, start.y as f32);
                let (x, y) = (end.x as f32, end.y as f32);
                let dx = x - a;
                let dy = y - b;
                let length = dx.hypot(dy);
                if length > 0.0 {
                    let stroke_width = (*stroke_width).max(1);
                    let head = arrow_head_size(length, f32::from(stroke_width));
                    let (ux, uy) = (dx / length * head, dy / length * head);
                    let to_f32 =
                        |px_x: f32, px_y: f32| origin + point(px(px_x / scale), px(px_y / scale));
                    let line_width = px((f32::from(stroke_width) / scale).max(1.0));
                    let mut path = PathBuilder::stroke(line_width);
                    path.move_to(to_f32(a, b));
                    path.line_to(to_f32(x, y));
                    path.move_to(to_f32(x - ux - uy * 0.55, y - uy + ux * 0.55));
                    path.line_to(to_f32(x, y));
                    path.line_to(to_f32(x - ux + uy * 0.55, y - uy - ux * 0.55));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, swatch_hsla(*color));
                    }
                }
            }
            Annotation::Brush {
                points,
                color,
                stroke_width,
            } => {
                if let Some(first) = points.first() {
                    let stroke_width = (*stroke_width).max(1);
                    let color = swatch_hsla(*color);
                    if points.iter().all(|point| point == first) {
                        let radius = ((f32::from(stroke_width) / scale) * 0.5).max(0.5);
                        let center = to_pixel(*first);
                        let dot = Bounds::new(
                            point(center.x - px(radius), center.y - px(radius)),
                            size(px(radius * 2.0), px(radius * 2.0)),
                        );
                        window.paint_quad(fill(dot, color).corner_radii(px(radius)));
                    } else {
                        let mut path =
                            PathBuilder::stroke(px((f32::from(stroke_width) / scale).max(1.0)));
                        path.move_to(to_pixel(*first));
                        for point in &points[1..] {
                            path.line_to(to_pixel(*point));
                        }
                        if let Ok(path) = path.build() {
                            window.paint_path(path, color);
                        }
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
    options: ToolOptions,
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
    let caret = Bounds::new(
        caret_origin,
        size(
            px(2.0),
            px((f32::from(options.font_size) / scale).max(14.0)),
        ),
    );
    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
        window.paint_quad(fill(caret, swatch_hsla(options.color)));
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use gpui_kit::{AssetSource as _, Bounds, point, px, size};

    use super::{
        CaptureIconAssets, Drag, DragKind, IconName, OverlayEdit, RectFill, ScreenPoint,
        ScreenRect, SelectionHandle, SelectionHit, TOOLBAR_ICON_NAMES, Tool, ToolOptions,
        compute_toolbar_placement, estimate_toolbar_dimensions, hit_test_selection,
        should_show_toolbar,
    };
    use crate::DEFAULT_ANNOTATION_COLOR;

    fn test_rect(x: i32, y: i32, width: u32, height: u32) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn display_image_tiles_keep_tail_colors_alpha_and_physical_offsets() {
        let edge = super::TILE_EDGE as u32;
        for (width, height) in [(edge + 7, 257), (13, edge + 3)] {
            let bounds = test_rect(-42, 73, width, height);
            let pixel = |x, y| {
                [
                    (3 * x + y) as u8,
                    (x + 7 * y) as u8,
                    (11 * x + 5 * y) as u8,
                    (y + 13) as u8,
                ]
            };
            let rgba = image::RgbaImage::from_fn(width, height, |x, y| image::Rgba(pixel(x, y)));
            let tiles = super::display_images(bounds, rgba.as_raw()).unwrap();
            assert_eq!(tiles.len(), 2);
            let (dx, dy) = if width > edge { (edge, 0) } else { (0, edge) };
            assert_eq!(
                tiles[0].bounds,
                test_rect(-42, 73, width.min(edge), height.min(edge))
            );
            assert_eq!(
                tiles[1].bounds,
                test_rect(-42 + dx as i32, 73 + dy as i32, width - dx, height - dy)
            );
            for tile in tiles {
                let bytes = tile.image.as_bytes(0).unwrap();
                assert_eq!(
                    bytes.len(),
                    tile.bounds.checked_capture_pixels().unwrap() * 4
                );
                for (index, bgra) in bytes.as_chunks::<4>().0.iter().enumerate() {
                    let stride = tile.bounds.width as usize;
                    let x = (tile.bounds.x - bounds.x) as u32 + (index % stride) as u32;
                    let y = (tile.bounds.y - bounds.y) as u32 + (index / stride) as u32;
                    let [r, g, b, a] = pixel(x, y);
                    assert_eq!(*bgra, [b, g, r, a]);
                }
            }
        }
    }

    fn window_detection_desktop() -> nianova_ext_sdk::ScreenSnapshot {
        use nianova_ext_sdk::{DetectedWindow, ScreenFrame, ScreenMonitor, ScreenSnapshot};

        let frames = [
            (1, test_rect(-192, -64, 192, 160), 144),
            (2, test_rect(0, -48, 192, 128), 96),
        ]
        .into_iter()
        .map(|(id, bounds, dpi)| {
            ScreenFrame::new(
                ScreenMonitor { id, bounds, dpi },
                vec![255; bounds.checked_capture_pixels().unwrap() * 4],
            )
            .unwrap()
        })
        .collect();
        let windows = [
            DetectedWindow::with_id(1, test_rect(-60, -30, 90, 60)),
            DetectedWindow::with_id(2, test_rect(-120, -40, 200, 80)),
        ];
        ScreenSnapshot::with_windows(frames, ScreenPoint { x: -30, y: -12 }, windows.to_vec())
            .unwrap()
    }

    #[test]
    fn hover_defaults_to_document_and_retains_manual_nested_level() {
        let desktop = window_detection_desktop();
        let nested = test_rect(-48, -22, 24, 24);
        let document = test_rect(-54, -26, 76, 51);
        let window = test_rect(-60, -30, 90, 60);
        let mut edit = OverlayEdit {
            hover_pos: Some(ScreenPoint { x: -35, y: -12 }),
            window_regions: [(1, vec![document, nested])].into_iter().collect(),
            ..Default::default()
        };
        assert!(edit.update_hover(&desktop));
        assert_eq!(edit.hovered_window, Some(document));
        let levels = edit.hover_candidates(&desktop);
        assert_eq!(&levels[..3], &[nested, document, window]);

        assert!(edit.resolve_hover(&levels, edit.hover_level.saturating_sub(1)));
        assert_eq!(edit.hovered_window, Some(nested));
        assert!(!edit.update_hover(&desktop));
        assert_eq!(edit.hovered_window, Some(nested));

        assert!(edit.resolve_hover(&levels, edit.hover_level.saturating_add(1)));
        assert_eq!(edit.hovered_window, Some(document));
        assert!(edit.resolve_hover(&levels, edit.hover_level.saturating_add(1)));
        assert_eq!(edit.hovered_window, Some(window));
    }

    #[test]
    fn window_hover_uses_z_order_monitor_fallback_and_exclusive_edges() {
        use super::detect_window_at;
        let desktop = window_detection_desktop();
        let window_at = |x, y| detect_window_at(&desktop, ScreenPoint { x, y });
        let front = desktop.windows()[0].bounds;
        let back = desktop.windows()[1].bounds;
        assert_eq!(window_at(-30, -12), Some(front));
        assert_eq!(window_at(20, -12), Some(front));
        assert_eq!(window_at(29, 29), Some(front));
        assert_eq!(window_at(30, 29), Some(back));
        assert_eq!(window_at(29, 30), Some(back));
        assert_eq!(
            window_at(-140, -50),
            Some(desktop.frames()[0].monitor().bounds)
        );
        assert_eq!(
            window_at(140, 65),
            Some(desktop.frames()[1].monitor().bounds)
        );
        assert_eq!(window_at(0, -49), None);
        assert_eq!(window_at(192, 0), None);
    }

    #[test]
    fn hover_candidates_use_only_the_front_window_and_clip_deduplicate_panes() {
        use std::collections::HashMap;

        use super::{frontmost_window_at, hover_candidates_at};

        let desktop = window_detection_desktop();
        let front = desktop.windows()[0];
        let back = desktop.windows()[1];
        let monitor = desktop.frames()[0].monitor().bounds;
        let leaf = test_rect(-45, -24, 30, 32);
        let parent = test_rect(-60, -28, 66, 48);
        let back_pane = test_rect(-100, -20, 86, 35);
        let regions = HashMap::from([
            (
                front.id,
                vec![
                    test_rect(-70, -28, 76, 48),
                    front.bounds,
                    test_rect(-42, -21, 31, 33),
                    test_rect(-100, -20, 24, 30),
                    test_rect(1, -20, 25, 30),
                    leaf,
                ],
            ),
            (back.id, vec![back_pane]),
        ]);

        let overlap = ScreenPoint { x: -30, y: -12 };
        assert_eq!(frontmost_window_at(&desktop, overlap), Some(front));
        assert_eq!(
            hover_candidates_at(&desktop, &regions, overlap),
            [leaf, parent, front.bounds, monitor],
        );

        let back_only = ScreenPoint { x: -80, y: -12 };
        assert_eq!(frontmost_window_at(&desktop, back_only), Some(back));
        assert_eq!(
            hover_candidates_at(&desktop, &regions, back_only),
            [back_pane, back.bounds, monitor],
        );
    }

    #[test]
    fn hover_candidates_fall_back_to_monitor_and_resolution_clamps_levels() {
        use super::{frontmost_window_at, hover_candidates_at, resolve_hover_rect};

        let desktop = window_detection_desktop();
        let monitor = desktop.frames()[0].monitor().bounds;
        let outside_windows = ScreenPoint { x: -140, y: -50 };
        assert_eq!(frontmost_window_at(&desktop, outside_windows), None);
        let fallback = hover_candidates_at(&desktop, &Default::default(), outside_windows);
        assert_eq!(fallback, [monitor]);
        assert_eq!(
            resolve_hover_rect(&fallback, usize::MAX),
            Some((monitor, 0))
        );

        let outside_desktop = ScreenPoint { x: 0, y: -49 };
        let empty = hover_candidates_at(&desktop, &Default::default(), outside_desktop);
        assert!(empty.is_empty());
        assert_eq!(resolve_hover_rect(&empty, 0), None);

        let front = desktop.windows()[0].bounds;
        let panes = [test_rect(-45, -24, 30, 32), front, monitor];
        assert_eq!(resolve_hover_rect(&panes, 1), Some((front, 1)));
        assert_eq!(resolve_hover_rect(&panes, usize::MAX), Some((monitor, 2)));
    }

    #[test]
    fn click_candidate_uses_dpi_threshold_and_drag_transition_is_sticky() {
        use super::drag_threshold_px;

        for (dpi, threshold) in [(72, 4), (96, 4), (120, 5), (144, 6), (192, 8)] {
            assert_eq!(drag_threshold_px(dpi), threshold, "DPI {dpi}");
            let candidate = Some(test_rect(-120, -60, 80, 50));
            let start = ScreenPoint { x: -90, y: -50 };
            for axis in [true, false] {
                let mut drag = Drag {
                    monitor: 1,
                    start,
                    end: start,
                    kind: DragKind::NewSelection {
                        candidate,
                        dragging: false,
                    },
                };
                let below = ScreenPoint {
                    x: start.x + threshold - 1,
                    y: start.y + threshold - 1,
                };
                drag.update(below, dpi);
                assert_eq!(drag.end, below);
                assert_eq!(
                    drag.kind,
                    DragKind::NewSelection {
                        candidate,
                        dragging: false
                    }
                );
                assert!(should_show_toolbar(Some(&drag.kind), false));
                let edge = ScreenPoint {
                    x: start.x - if axis { threshold } else { 0 },
                    y: start.y - if axis { 0 } else { threshold },
                };
                drag.update(edge, dpi);
                assert_eq!(
                    drag.kind,
                    DragKind::NewSelection {
                        candidate,
                        dragging: true
                    }
                );
                assert!(!should_show_toolbar(Some(&drag.kind), false));
                drag.update(below, dpi);
                assert_eq!(
                    drag.kind,
                    DragKind::NewSelection {
                        candidate,
                        dragging: true
                    }
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a Windows GPUI graphics session for the hidden overlay window"]
    fn native_hover_probes_once_and_commits_the_highlighted_level() {
        use std::sync::mpsc::{Receiver, sync_channel};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        use gpui_kit::{
            AppContext as _, KeyDownEvent, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent,
            MouseUpEvent, ScrollDelta, ScrollEvent,
        };
        use nianova_ext_sdk::{HostScreenCapture, Result, ScreenSnapshot};
        use nianova_ui_sdk::{
            ExtensionUiContext, HostWindowActions, WindowAnchorRect, WindowSlotContext,
        };

        struct WindowActions;
        impl HostWindowActions for WindowActions {
            fn active_monitor_bounds(&self) -> Option<WindowAnchorRect> {
                None
            }
        }

        struct Probe {
            regions: Vec<ScreenRect>,
            release: Mutex<Option<Receiver<()>>>,
            calls: Mutex<Vec<(u64, ScreenRect)>>,
        }
        impl HostScreenCapture for Probe {
            fn capture_desktop(&self) -> Result<ScreenSnapshot> {
                panic!("the overlay already has a desktop snapshot");
            }

            fn detect_window_regions(
                &self,
                id: u64,
                bounds: ScreenRect,
            ) -> Result<Vec<ScreenRect>> {
                self.calls.lock().unwrap().push((id, bounds));
                let release = self.release.lock().unwrap().take();
                if let Some(release) = release {
                    release.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                Ok(self.regions.clone())
            }
        }

        let leaf = test_rect(-45, -24, 27, 24);
        let sibling = test_rect(-18, -24, 27, 24);
        let parent = test_rect(-54, -28, 72, 50);
        let (release, wait) = sync_channel(1);
        let backend = Arc::new(Probe {
            regions: vec![parent, leaf, sibling],
            release: Mutex::new(Some(wait)),
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        let (manager, service) = crate::tests::active_capture_with_backend(&dir, backend.clone());
        let runtime = service.runtime().unwrap();
        let owner = crate::ui::CaptureWindows::new(service);
        let storage = manager.ui_storage_for(crate::EXT_CAPTURE_ID).unwrap();
        let ui =
            ExtensionUiContext::new(crate::EXT_CAPTURE_ID, storage, None, None, Arc::new(|_| {}));
        let context = WindowSlotContext::new(ui, Arc::new(WindowActions), false);
        let desktop = window_detection_desktop();
        let front = desktop.windows()[0];
        let monitor = desktop.frames()[0].monitor();
        let session = Arc::new(super::OverlaySession::new(
            1,
            Arc::new(desktop),
            runtime,
            context,
        ));

        gpui_kit::application().run(move |cx| {
            gpui_kit::init(cx);
            let view_session = Arc::clone(&session);
            let opened = cx.open_window(
                gpui_kit::WindowOptions {
                    show: false,
                    focus: false,
                    ..Default::default()
                },
                move |window, cx| {
                    cx.new(|cx| {
                        super::OverlayView::new(
                            owner,
                            view_session,
                            monitor,
                            Vec::new(),
                            window,
                            cx,
                        )
                    })
                },
            );
            cx.spawn(async move |cx| {
                let opened = opened.await;
                let position = |x| {
                    point(
                        px((x - monitor.bounds.x) as f32 / 1.5),
                        px((-12 - monitor.bounds.y) as f32 / 1.5),
                    )
                };
                let mouse = |x| MouseMoveEvent {
                    position: position(x),
                    pressed_button: None,
                    modifiers: Default::default(),
                };
                let highlight = || {
                    let edit = session.edit.lock();
                    (edit.hovered_window, edit.hover_level)
                };
                let handle = match opened {
                    Ok(handle) => handle,
                    Err(error) => {
                        cx.update(|cx| cx.quit());
                        panic!("opening the hidden overlay failed: {error}");
                    }
                };
                let before = cx.update(|cx| {
                    handle.update(cx, |view, window, cx| {
                        for x in [-30, -28, -14] {
                            view.mouse_move(&mouse(x), window, cx);
                        }
                        highlight()
                    })
                });
                release.send(()).unwrap();

                let deadline = Instant::now() + Duration::from_secs(5);
                while !session.edit.lock().window_regions.contains_key(&front.id)
                    && Instant::now() < deadline
                {
                    cx.background_executor()
                        .timer(Duration::from_millis(10))
                        .await;
                }
                cx.update(|cx| {
                    cx.quit();
                    let check = |rect, level| assert_eq!(highlight(), (Some(rect), level));
                    assert_eq!(before.unwrap(), (Some(front.bounds), 0));
                    assert_eq!(*backend.calls.lock().unwrap(), [(front.id, front.bounds)]);
                    assert_eq!(
                        session.edit.lock().window_regions.get(&front.id),
                        Some(&backend.regions)
                    );
                    check(parent, 1);

                    handle
                        .update(cx, |view, window, cx| {
                            let key = |key| KeyDownEvent {
                                keystroke: Keystroke::parse(key).unwrap(),
                                is_held: false,
                                prefer_character_input: false,
                            };
                            let wheel = |delta| ScrollEvent {
                                position: position(-14),
                                delta,
                                modifiers: Default::default(),
                                touch_phase: Default::default(),
                                source: Default::default(),
                            };

                            view.key_down(&key("shift-tab"), window, cx);
                            check(sibling, 0);
                            view.key_down(&key("tab"), window, cx);
                            check(parent, 1);
                            view.mouse_move(&mouse(-13), window, cx);
                            check(parent, 1);
                            view.scroll_wheel(
                                &wheel(ScrollDelta::Lines(point(0., 1.))),
                                window,
                                cx,
                            );
                            check(front.bounds, 2);
                            view.scroll_wheel(
                                &wheel(ScrollDelta::Pixels(point(px(0.), px(12.)))),
                                window,
                                cx,
                            );
                            check(monitor.bounds, 3);
                            view.key_down(&key("tab"), window, cx);
                            check(monitor.bounds, 3);
                            view.scroll_wheel(
                                &wheel(ScrollDelta::Lines(point(1., 0.))),
                                window,
                                cx,
                            );
                            check(monitor.bounds, 3);
                            view.key_down(&key("shift-tab"), window, cx);
                            check(front.bounds, 2);
                            view.scroll_wheel(
                                &wheel(ScrollDelta::Pages(point(0., -1.))),
                                window,
                                cx,
                            );
                            check(parent, 1);
                            view.scroll_wheel(
                                &wheel(ScrollDelta::Lines(point(0., -1.))),
                                window,
                                cx,
                            );
                            check(sibling, 0);
                            view.scroll_wheel(
                                &wheel(ScrollDelta::Lines(point(0., -1.))),
                                window,
                                cx,
                            );
                            check(sibling, 0);
                            view.key_down(&key("tab"), window, cx);
                            view.mouse_move(&mouse(-19), window, cx);
                            check(parent, 1);
                            view.key_down(&key("shift-tab"), window, cx);
                            check(leaf, 0);
                            view.key_down(&key("tab"), window, cx);
                            check(parent, 1);
                        })
                        .unwrap();
                    gpui_kit::AnyWindowHandle::from(handle)
                        .update(cx, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();

                    handle
                        .update(cx, |view, window, cx| {
                            assert_eq!(view.displayed_hover, Some((Some(front), parent)));
                            let key = |key| KeyDownEvent {
                                keystroke: Keystroke::parse(key).unwrap(),
                                is_held: false,
                                prefer_character_input: false,
                            };
                            // Change the internal candidate before the next paint.
                            view.key_down(&key("tab"), window, cx);
                            check(front.bounds, 2);
                            view.mouse_down(
                                &MouseDownEvent {
                                    button: MouseButton::Left,
                                    position: position(-19),
                                    modifiers: Default::default(),
                                    click_count: 1,
                                    first_mouse: false,
                                },
                                window,
                                cx,
                            );
                            view.key_down(&key("tab"), window, cx);
                            view.mouse_up(
                                &MouseUpEvent {
                                    button: MouseButton::Left,
                                    position: position(-16),
                                    modifiers: Default::default(),
                                    click_count: 1,
                                },
                                window,
                                cx,
                            );
                            assert_eq!(session.edit.lock().editor().unwrap().selection(), parent);
                            view.key_down(&key("tab"), window, cx);
                            assert_eq!(session.edit.lock().editor().unwrap().selection(), parent);
                            window.remove_window();
                        })
                        .unwrap();
                });
            })
            .detach();
        });
    }

    #[test]
    #[ignore = "requires a Windows GPUI graphics session for the hidden overlay window"]
    fn native_overlay_click_then_drag_preserves_the_selection_contract() {
        use gpui_kit::{
            AppContext as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
        };
        use nianova_ui_sdk::{
            ExtensionUiContext, HostWindowActions, WindowAnchorRect, WindowSlotContext,
        };
        use std::sync::Arc;

        struct WindowActions;
        impl HostWindowActions for WindowActions {
            fn active_monitor_bounds(&self) -> Option<WindowAnchorRect> {
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (manager, service) = crate::tests::active_capture(&dir);
        let runtime = service.runtime().unwrap();
        let owner = crate::ui::CaptureWindows::new(service);
        let storage = manager.ui_storage_for(crate::EXT_CAPTURE_ID).unwrap();
        let ui =
            ExtensionUiContext::new(crate::EXT_CAPTURE_ID, storage, None, None, Arc::new(|_| {}));
        let context = WindowSlotContext::new(ui, Arc::new(WindowActions), false);
        let desktop = window_detection_desktop();
        let front = desktop.windows()[0].bounds;
        let left = desktop.frames()[0].monitor();
        let right = desktop.frames()[1].monitor();
        let session = Arc::new(super::OverlaySession::new(
            1,
            Arc::new(desktop),
            runtime,
            context,
        ));
        assert_eq!(session.edit.lock().hovered_window, Some(front));
        assert_eq!(session.edit.lock().hover_monitor, Some(left.id));

        gpui_kit::application().run(move |cx| {
            gpui_kit::init(cx);
            let view_session = Arc::clone(&session);
            let opened = cx.open_window(
                gpui_kit::WindowOptions {
                    show: false,
                    focus: false,
                    ..Default::default()
                },
                move |window, cx| {
                    cx.new(|cx| {
                        super::OverlayView::new(owner, view_session, left, Vec::new(), window, cx)
                    })
                },
            );
            cx.spawn(async move |cx| {
                let result = opened.await;
                cx.update(|cx| {
                    cx.quit();
                    result
                        .unwrap()
                        .update(cx, |view, window, cx| {
                            let position = |x, y| {
                                point(
                                    px((x - left.bounds.x) as f32 / 1.5),
                                    px((y - left.bounds.y) as f32 / 1.5),
                                )
                            };
                            let mut gesture = |start, end| {
                                view.mouse_down(
                                    &MouseDownEvent {
                                        button: MouseButton::Left,
                                        position: start,
                                        modifiers: Default::default(),
                                        click_count: 1,
                                        first_mouse: false,
                                    },
                                    window,
                                    cx,
                                );
                                view.mouse_move(
                                    &MouseMoveEvent {
                                        position: end,
                                        pressed_button: Some(MouseButton::Left),
                                        modifiers: Default::default(),
                                    },
                                    window,
                                    cx,
                                );
                                view.mouse_up(
                                    &MouseUpEvent {
                                        button: MouseButton::Left,
                                        position: end,
                                        modifiers: Default::default(),
                                        click_count: 1,
                                    },
                                    window,
                                    cx,
                                );
                            };
                            let selection = || session.edit.lock().editor().unwrap().selection();
                            gesture(position(-30, -12), position(-25, -10));
                            assert_eq!(selection(), front);
                            assert_eq!(session.edit.lock().toolbar_monitor, left.id);
                            gesture(position(-100, -20), position(-99, -20));
                            assert_eq!(selection(), front);
                            gesture(position(-100, -20), position(20, 30));
                            let manual = test_rect(-100, -20, 120, 50);
                            assert_eq!(selection(), manual);
                            assert_eq!(session.edit.lock().toolbar_monitor, right.id);

                            gesture(position(-100, -20), position(-110, -25));
                            assert_eq!(selection(), test_rect(-110, -25, 130, 55));
                            gesture(position(-40, 0), position(-36, 6));
                            assert_eq!(selection(), test_rect(-106, -19, 130, 55));
                            window.remove_window();
                        })
                        .unwrap();
                });
            })
            .detach();
        });
    }

    #[test]
    #[ignore = "requires a Windows GPUI graphics session for hidden capture windows"]
    fn native_long_capture_rejects_cross_monitor_and_starts_single_monitor() {
        use gpui_kit::{AnyWindowHandle, App, DisplayId, Task, Window};
        use nianova_ext_sdk::{
            CapturedRegionFrame, HostRegionCaptureSession, HostScreenCapture, NianovaError, Result,
            ScreenMonitor, ScreenSnapshot,
        };
        use nianova_ui_sdk::{
            CaptureBorder, ExtensionUiContext, HostWindowActions, RestoreCaptureWindows,
            WindowAnchorRect, WindowSlotContext, WindowSlotFactory,
        };
        use std::sync::Arc;
        use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
        use std::time::{Duration, Instant};

        #[derive(Debug, PartialEq, Eq)]
        enum Handoff {
            Control,
            Border,
            Hide,
            Start,
            Restore,
        }

        type Events = Arc<parking_lot::Mutex<Vec<Handoff>>>;
        struct Backend {
            desktop: ScreenSnapshot,
            events: Events,
            requests: parking_lot::Mutex<Vec<(u64, ScreenRect)>>,
            frames: parking_lot::Mutex<Option<Receiver<CapturedRegionFrame>>>,
        }
        impl HostScreenCapture for Backend {
            fn capture_desktop(&self) -> Result<ScreenSnapshot> {
                Ok(self.desktop.clone())
            }

            fn start_region_session(
                &self,
                monitor: u64,
                region: ScreenRect,
            ) -> Result<Box<dyn HostRegionCaptureSession>> {
                self.events.lock().push(Handoff::Start);
                let mut requests = self.requests.lock();
                requests.push((monitor, region));
                if requests.len() <= 2 {
                    return Err(NianovaError::Platform("test capture failure".into()));
                }
                Ok(Box::new(Session(self.frames.lock().take().unwrap())))
            }
        }

        struct Session(Receiver<CapturedRegionFrame>);
        impl HostRegionCaptureSession for Session {
            fn grab_frame(&mut self) -> Result<CapturedRegionFrame> {
                panic!("handoff should wait through the streaming entry point");
            }

            fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedRegionFrame>> {
                match self.0.recv_timeout(timeout) {
                    Ok(frame) => Ok(Some(frame)),
                    Err(RecvTimeoutError::Timeout) => Ok(None),
                    Err(RecvTimeoutError::Disconnected) => {
                        Err(NianovaError::Platform("test frame source closed".into()))
                    }
                }
            }
        }

        #[derive(Default)]
        struct WindowActions {
            shown: parking_lot::Mutex<Vec<(AnyWindowHandle, ScreenMonitor)>>,
            controls: parking_lot::Mutex<Vec<(AnyWindowHandle, ScreenMonitor, Option<ScreenRect>)>>,
            click_through: parking_lot::Mutex<Vec<AnyWindowHandle>>,
            events: Events,
        }
        impl HostWindowActions for WindowActions {
            fn active_monitor_bounds(&self) -> Option<WindowAnchorRect> {
                None
            }

            fn capture_display_id(&self, _: ScreenMonitor, cx: &App) -> Option<DisplayId> {
                cx.displays().first().map(|display| display.id())
            }

            fn show_capture_surface(
                &self,
                window: AnyWindowHandle,
                monitor: ScreenMonitor,
                _: bool,
                _: &mut App,
            ) -> Task<Result<()>> {
                self.shown.lock().push((window, monitor));
                Task::ready(Ok(()))
            }

            fn show_long_capture_surface(
                &self,
                window: AnyWindowHandle,
                monitor: ScreenMonitor,
                region: Option<ScreenRect>,
                _: &mut App,
            ) -> Task<Result<()>> {
                self.events.lock().push(Handoff::Control);
                self.controls.lock().push((window, monitor, region));
                Task::ready(Ok(()))
            }

            fn show_capture_border(
                &self,
                monitor: ScreenMonitor,
                region: ScreenRect,
            ) -> Result<Option<CaptureBorder>> {
                let controls = self.controls.lock();
                let (_, control, selected) = controls.last().unwrap();
                assert_eq!(control.id, monitor.id);
                assert_eq!(*selected, Some(region));
                assert!(super::intersection(control.bounds, region).is_none());
                self.events.lock().push(Handoff::Border);
                Err(NianovaError::Platform("test outline unavailable".into()))
            }

            fn hide_capture_overlays(
                &self,
                overlays: Vec<AnyWindowHandle>,
                control: AnyWindowHandle,
                _: &mut App,
            ) -> Task<Result<RestoreCaptureWindows>> {
                let shown = self.shown.lock();
                assert_eq!(shown.len(), 2);
                assert_eq!(overlays.len(), shown.len());
                assert!(shown.iter().all(|(handle, _)| overlays.contains(handle)));
                assert_eq!(self.controls.lock().last().unwrap().0, control);
                assert!(!overlays.contains(&control));
                self.events.lock().push(Handoff::Hide);
                let events = Arc::clone(&self.events);
                Task::ready(Ok(Box::new(move |_| {
                    events.lock().push(Handoff::Restore);
                    Task::ready(())
                })))
            }

            fn set_window_excluded_from_capture(&self, _: &Window, _: bool, _: &mut App) -> bool {
                true
            }

            fn set_window_click_through(
                &self,
                window: &Window,
                enabled: bool,
                _: &mut App,
            ) -> bool {
                assert!(enabled);
                self.click_through.lock().push(window.window_handle());
                true
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let desktop = window_detection_desktop();
        let left = desktop.frames()[0].monitor();
        let actions = Arc::new(WindowActions::default());
        let (send_frame, frames) = sync_channel(1);
        let backend = Arc::new(Backend {
            desktop,
            events: Arc::clone(&actions.events),
            requests: Default::default(),
            frames: parking_lot::Mutex::new(Some(frames)),
        });
        let (manager, service) = crate::tests::active_capture_with_backend(&dir, backend.clone());
        let owner = crate::ui::CaptureWindows::new(service);
        let factory =
            crate::ui::CaptureWindowFactory::new(crate::CMD_CAPTURE_START, Arc::clone(&owner));
        let storage = manager.ui_storage_for(crate::EXT_CAPTURE_ID).unwrap();
        let ui =
            ExtensionUiContext::new(crate::EXT_CAPTURE_ID, storage, None, None, Arc::new(|_| {}));
        let context = WindowSlotContext::new(ui, actions.clone(), false);
        let across = test_rect(-10, 0, 24, 30);
        let within = test_rect(-64, 0, 24, 30);

        gpui_kit::application().run(move |cx| {
            gpui_kit::init(cx);
            factory.open_with_context(None, &context, cx).unwrap();
            cx.spawn(async move |cx| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while actions.shown.lock().len() < 2 && Instant::now() < deadline {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }
                let (overlay, session) = cx.update(|cx| {
                    let overlay = actions
                        .shown
                        .lock()
                        .iter()
                        .find(|(_, monitor)| monitor.id == left.id)
                        .copied();
                    let Some((overlay, _)) = overlay else {
                        cx.quit();
                        panic!("left overlay did not open");
                    };
                    let session = overlay
                        .update(cx, |_, window, cx| {
                            let root = gpui_kit::base::Root::read(window, cx);
                            let view = root
                                .view()
                                .clone()
                                .downcast::<super::OverlayView>()
                                .ok()
                                .unwrap();
                            view.update(cx, |view, cx| {
                                view.session.edit.lock().set_selection(across, left.id);
                                view.start_long_capture(window, cx);
                                {
                                    let edit = view.session.edit.lock();
                                    assert_eq!(edit.editor().unwrap().selection(), across);
                                    assert!(edit.feedback.as_deref().is_some_and(|message| {
                                        message.contains("仅支持单个显示器")
                                    }));
                                }
                                assert!(actions.click_through.lock().is_empty());
                                assert!(actions.events.lock().is_empty());
                                assert!(backend.requests.lock().is_empty());
                                view.session.edit.lock().set_selection(within, left.id);
                                view.start_long_capture(window, cx);
                                assert!(view.session.edit.lock().preparing);
                                Arc::clone(&view.session)
                            })
                        })
                        .unwrap();
                    (overlay, session)
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while session.edit.lock().preparing && Instant::now() < deadline {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }
                cx.update(|cx| {
                    assert_eq!(
                        *actions.events.lock(),
                        [
                            Handoff::Control,
                            Handoff::Border,
                            Handoff::Hide,
                            Handoff::Start,
                            Handoff::Start,
                            Handoff::Restore,
                        ]
                    );
                    assert_eq!(*backend.requests.lock(), [(left.id, within); 2]);
                    let failed_control = actions.controls.lock()[0].0;
                    assert!(failed_control.update(cx, |_, _, _| ()).is_err());
                    {
                        let edit = session.edit.lock();
                        assert!(!edit.closed && !edit.preparing);
                        assert_eq!(edit.editor().unwrap().selection(), within);
                        assert!(edit.feedback.as_deref().is_some_and(|text| {
                            text.contains("test capture failure") && text.contains("可重试")
                        }));
                    }
                    overlay
                        .update(cx, |_, window, cx| {
                            let view = gpui_kit::base::Root::read(window, cx)
                                .view()
                                .clone()
                                .downcast::<super::OverlayView>()
                                .ok()
                                .unwrap();
                            view.update(cx, |view, cx| view.start_long_capture(window, cx));
                        })
                        .unwrap();
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while backend.requests.lock().len() < 3 && Instant::now() < deadline {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }
                assert_eq!(*backend.requests.lock(), [(left.id, within); 3]);
                {
                    let edit = session.edit.lock();
                    assert!(!edit.closed && edit.preparing);
                    assert_eq!(edit.editor().unwrap().selection(), within);
                }
                let frame = CapturedRegionFrame::new(
                    within,
                    vec![255; within.checked_capture_pixels().unwrap() * 4],
                )
                .unwrap();
                send_frame.send(frame).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !session.edit.lock().closed && Instant::now() < deadline {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }
                cx.update(|cx| {
                    assert!(
                        session.edit.lock().closed,
                        "first clean frame must commit handoff"
                    );
                    assert!(overlay.update(cx, |_, _, _| ()).is_err());
                    let control = actions.controls.lock()[1].0;
                    assert!(control.update(cx, |_, _, _| ()).is_ok());
                    assert!(actions.click_through.lock().is_empty());
                    assert_eq!(
                        *actions.events.lock(),
                        [
                            Handoff::Control,
                            Handoff::Border,
                            Handoff::Hide,
                            Handoff::Start,
                            Handoff::Start,
                            Handoff::Restore,
                            Handoff::Control,
                            Handoff::Border,
                            Handoff::Hide,
                            Handoff::Start,
                        ]
                    );
                    owner.close_long_capture(None, cx);
                    cx.quit();
                });
            })
            .detach();
        });
    }

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<gpui_kit::Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
    }

    fn annotate_drag(tool: Tool, options: ToolOptions) -> DragKind {
        DragKind::Annotate {
            tool,
            brush: Vec::new(),
            options,
        }
    }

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

    #[test]
    fn capture_icon_assets_embed_every_toolbar_icon() {
        assert_eq!(TOOLBAR_ICON_NAMES.len(), 14);
        assert!(TOOLBAR_ICON_NAMES.contains(&IconName::ScanText));
        assert!(TOOLBAR_ICON_NAMES.contains(&IconName::ChevronsDown));
        let mut paths = BTreeSet::new();
        for icon_name in TOOLBAR_ICON_NAMES {
            let path = icon_name.path();
            let path_str: &str = path.as_ref();
            assert!(
                paths.insert(path_str.to_owned()),
                "duplicate toolbar icon path {path_str}"
            );
            let bytes = CaptureIconAssets
                .load(path_str)
                .unwrap_or_else(|err| panic!("failed to load embedded icon {path_str}: {err}"))
                .unwrap_or_else(|| panic!("toolbar icon {path_str} is not embedded"));
            assert!(!bytes.is_empty(), "embedded icon {path_str} has no bytes");
            let svg = std::str::from_utf8(&bytes)
                .unwrap_or_else(|err| panic!("icon {path_str} is not valid UTF-8: {err}"));
            assert!(
                svg.contains("<svg"),
                "icon {path_str} does not contain an <svg> root: {svg}"
            );
        }
        assert_eq!(paths.len(), 14);
        assert!(
            CaptureIconAssets
                .load("icons/definitely-not-embedded.svg")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn toolbar_placement_and_auto_hide_predicate() {
        let viewport = size(px(800.0), px(600.0));
        let toolbar_width = 200.0;
        let toolbar_height = 40.0;

        // 1. Enough space below the selection: external placement below, above_selection=false.
        let below = compute_toolbar_placement(
            bounds(100.0, 100.0, 200.0, 100.0),
            viewport,
            toolbar_width,
            toolbar_height,
        );
        assert_eq!(below.x, 100.0);
        assert_eq!(below.y, 208.0);
        assert_eq!(below.width, toolbar_width);
        assert_eq!(below.height, toolbar_height);
        assert!(!below.above_selection);
        assert!(!below.inside_selection);

        // 2. Not enough space below, fits above: external placement above, above_selection=true.
        let above = compute_toolbar_placement(
            bounds(100.0, 500.0, 200.0, 80.0),
            viewport,
            toolbar_width,
            toolbar_height,
        );
        assert_eq!(above.x, 100.0);
        assert_eq!(above.y, 452.0);
        assert!(above.above_selection);
        assert!(!above.inside_selection);

        // 3. Neither above nor below fits: falls back inside the bottom of the selection.
        let inside = compute_toolbar_placement(
            bounds(100.0, 10.0, 200.0, 180.0),
            size(px(800.0), px(200.0)),
            toolbar_width,
            toolbar_height,
        );
        assert_eq!(inside.x, 100.0);
        assert_eq!(inside.y, 142.0);
        assert!(!inside.above_selection);
        assert!(inside.inside_selection);

        // 4. Fallback placement edge exactly flush with the selection boundary does NOT count
        // as inside (overlap requires strictly positive intersection area).
        let flush = compute_toolbar_placement(
            bounds(100.0, 48.0, 200.0, 8.0),
            size(px(800.0), px(100.0)),
            toolbar_width,
            toolbar_height,
        );
        assert_eq!(flush.y, 8.0);
        assert_eq!(flush.y + flush.height, 48.0); // bottom touches selection top at 48
        assert!(!flush.above_selection);
        assert!(!flush.inside_selection);

        // Horizontal clamping keeps the toolbar within viewport margins.
        let clamped_left = compute_toolbar_placement(
            bounds(0.0, 100.0, 20.0, 40.0),
            viewport,
            toolbar_width,
            toolbar_height,
        );
        assert_eq!(clamped_left.x, 8.0);
        let clamped_right = compute_toolbar_placement(
            bounds(780.0, 100.0, 20.0, 40.0),
            viewport,
            toolbar_width,
            toolbar_height,
        );
        assert_eq!(clamped_right.x, 800.0 - toolbar_width - 8.0);

        // Auto-hide predicate across drag kinds and placement inside/outside selection.
        assert!(should_show_toolbar(None, false));
        assert!(should_show_toolbar(None, true));

        let initial = ScreenRect {
            x: 0,
            y: 0,
            width: 40,
            height: 30,
        };
        for drag in [
            DragKind::NewSelection {
                candidate: None,
                dragging: true,
            },
            DragKind::ResizeSelection {
                initial,
                handle: SelectionHandle::BottomRight,
            },
            DragKind::MoveSelection { initial },
        ] {
            assert!(!should_show_toolbar(Some(&drag), false));
            assert!(!should_show_toolbar(Some(&drag), true));
        }

        let annotate = annotate_drag(Tool::Rect, ToolOptions::default());
        assert!(should_show_toolbar(Some(&annotate), false));
        assert!(!should_show_toolbar(Some(&annotate), true));
    }

    #[test]
    fn toolbar_rem_scale_boundaries_clamp_font_ratios() {
        // `toolbar_rem_scale(cx)` computes `(f32::from(cx.theme().font_size) / 16.0).clamp(0.75, 2.0)`.
        // Constructing `&App` requires gpui's `test-support` feature (not enabled), so verify the
        // exact font-ratio-to-scale mapping here and exercise those scales on dimensions below.
        let rem_scale_for_font_px = |font_px: f32| (font_px / 16.0).clamp(0.75, 2.0);
        assert!((rem_scale_for_font_px(0.5 * 16.0) - 0.75).abs() < f32::EPSILON);
        assert!((rem_scale_for_font_px(16.0) - 1.0).abs() < f32::EPSILON);
        assert!((rem_scale_for_font_px(24.0) - 1.5).abs() < f32::EPSILON);
        assert!((rem_scale_for_font_px(3.0 * 16.0) - 2.0).abs() < f32::EPSILON);

        // Verify estimate_toolbar_dimensions itself scales predictably at clamp boundaries.
        let (_, base_h) = estimate_toolbar_dimensions(Tool::Select, false, false, 1.0);
        let (_, min_h) = estimate_toolbar_dimensions(Tool::Select, false, false, 0.75);
        assert!(min_h < base_h);
        assert!((min_h - (48.0 * 0.75 + 2.0)).abs() < 1e-3);
        assert!((base_h - (48.0 + 2.0)).abs() < 1e-3);
    }

    #[test]
    fn estimate_toolbar_dimensions_covers_all_tools_modes_and_scales() {
        let tools = [
            Tool::Select,
            Tool::Rect,
            Tool::Arrow,
            Tool::Brush,
            Tool::Mosaic,
            Tool::Text,
        ];
        let scales = [0.75_f32, 1.0, 1.5, 2.0];

        for tool in tools {
            for typing in [false, true] {
                for has_feedback in [false, true] {
                    let mut prev_w = 0.0_f32;
                    let mut prev_h = 0.0_f32;
                    for scale in scales {
                        let (w, h) = estimate_toolbar_dimensions(tool, typing, has_feedback, scale);
                        assert!(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0);
                        assert!(w > prev_w, "width must grow with rem_scale for {tool:?}");
                        assert!(h > prev_h, "height must grow with rem_scale for {tool:?}");
                        prev_w = w;
                        prev_h = h;

                        // Main toolbar is 14 icon buttons (448*rs: groups of 6 + 2 + 6)
                        // + 11 inner group gaps (44*rs) + 4 inter-item bar gaps (24*rs)
                        // + 2 separators (2px) + Toolbar px (12*rs).
                        let main_bar_min_w = 528.0 * scale + 2.0;
                        assert!(
                            w >= main_bar_min_w + 8.0 * scale + 2.0 - 1e-3,
                            "outer estimate width {w} must fit main bar at scale {scale} for {tool:?}"
                        );
                        let expected_w = main_bar_min_w + 8.0 * scale + 2.0;
                        assert!(
                            (w - expected_w).abs() < 1e-3,
                            "estimate width {w} vs expected {expected_w} for {tool:?} at scale {scale}"
                        );

                        let expected_h = 48.0 * scale
                            + 2.0
                            + if tool != Tool::Select {
                                32.0 * scale + 1.0
                            } else {
                                0.0
                            }
                            + if typing { 36.0 * scale } else { 0.0 }
                            + if has_feedback { 24.0 * scale } else { 0.0 };
                        assert!(
                            (h - expected_h).abs() < 1e-3,
                            "unexpected height {h} vs {expected_h} for {tool:?}"
                        );
                    }

                    // Select without a context bar is never taller than any context-bar mode.
                    let (_, select_h) =
                        estimate_toolbar_dimensions(Tool::Select, typing, has_feedback, 1.0);
                    for other in tools.into_iter().filter(|t| *t != Tool::Select) {
                        let (_, other_h) =
                            estimate_toolbar_dimensions(other, typing, has_feedback, 1.0);
                        assert!(select_h <= other_h);
                    }
                }
            }
        }
    }

    #[test]
    fn estimated_toolbar_dimensions_stay_inside_viewport_for_edge_and_narrow_cases() {
        let tools = [
            Tool::Select,
            Tool::Rect,
            Tool::Arrow,
            Tool::Brush,
            Tool::Mosaic,
            Tool::Text,
        ];
        let scales = [0.75_f32, 1.0, 1.5, 2.0];
        let viewports = [
            (1920.0, 1080.0),
            (1024.0, 768.0),
            (480.0, 640.0),
            (360.0, 640.0),
            (240.0, 640.0),
            (120.0, 320.0),
        ];

        for (vw, vh) in viewports {
            let viewport = size(px(vw), px(vh));
            let selections = [
                bounds(0.0, 0.0, 40.0, 40.0),
                bounds(vw - 20.0, 0.0, 20.0, 40.0),
                bounds(0.0, vh - 20.0, 40.0, 20.0),
                bounds(vw - 20.0, vh - 20.0, 20.0, 20.0),
                bounds(vw * 0.5 - 10.0, vh * 0.5 - 10.0, 20.0, 20.0),
                bounds(-30.0, -20.0, 60.0, 60.0),
            ];
            for (tool, typing, has_feedback, scale) in tools
                .into_iter()
                .flat_map(|tool| {
                    [false, true].into_iter().flat_map(move |typing| {
                        [false, true]
                            .into_iter()
                            .map(move |feedback| (tool, typing, feedback))
                    })
                })
                .flat_map(|(tool, typing, feedback)| {
                    scales
                        .into_iter()
                        .map(move |scale| (tool, typing, feedback, scale))
                })
            {
                let (tw, th) = estimate_toolbar_dimensions(tool, typing, has_feedback, scale);
                for selection in selections {
                    let placement = compute_toolbar_placement(selection, viewport, tw, th);
                    assert!(
                        placement.width <= vw + 1e-3,
                        "toolbar width {} exceeds viewport {vw}",
                        placement.width
                    );
                    assert!(
                        placement.x >= -1e-3 && placement.x + placement.width <= vw + 1e-3,
                        "toolbar x range [{}..{}] escapes viewport width {vw}",
                        placement.x,
                        placement.x + placement.width
                    );
                    assert!(
                        placement.y >= -1e-3 && placement.y + placement.height <= vh + 1e-3,
                        "toolbar y range [{}..{}] escapes viewport height {vh}",
                        placement.y,
                        placement.y + placement.height
                    );
                }
            }
        }
    }

    #[test]
    fn handle_hit_test_prioritizes_corners_and_respects_dpi() {
        use crate::editor::SelectionHandle as H;

        let selection = ScreenRect {
            x: 100,
            y: 100,
            width: 200,
            height: 100,
        };
        let handle = |x, y, dpi| hit_test_selection(selection, ScreenPoint { x, y }, dpi);

        assert_eq!(
            handle(100, 100, 144),
            Some(SelectionHit::Handle(H::TopLeft))
        );
        assert_eq!(
            handle(300, 100, 144),
            Some(SelectionHit::Handle(H::TopRight))
        );
        assert_eq!(
            handle(100, 200, 144),
            Some(SelectionHit::Handle(H::BottomLeft))
        );
        assert_eq!(
            handle(300, 200, 144),
            Some(SelectionHit::Handle(H::BottomRight))
        );

        // Corners beat edges and interior even when well inside or along a border.
        assert_eq!(
            handle(111, 100, 144),
            Some(SelectionHit::Handle(H::TopLeft))
        );
        assert_eq!(
            handle(100, 111, 144),
            Some(SelectionHit::Handle(H::TopLeft))
        );
        assert_eq!(
            handle(108, 108, 144),
            Some(SelectionHit::Handle(H::TopLeft))
        );
        assert_eq!(
            handle(292, 105, 144),
            Some(SelectionHit::Handle(H::TopRight))
        );
        assert_eq!(
            handle(106, 194, 144),
            Some(SelectionHit::Handle(H::BottomLeft))
        );
        assert_eq!(
            handle(294, 194, 144),
            Some(SelectionHit::Handle(H::BottomRight))
        );

        // Edge midpoints and edge lines (both inside and outside).
        assert_eq!(handle(200, 100, 144), Some(SelectionHit::Handle(H::Top)));
        assert_eq!(handle(200, 200, 144), Some(SelectionHit::Handle(H::Bottom)));
        assert_eq!(handle(100, 150, 144), Some(SelectionHit::Handle(H::Left)));
        assert_eq!(handle(300, 150, 144), Some(SelectionHit::Handle(H::Right)));

        // At dpi=144 (1.5x of 96), 8dp radius equals 12 physical pixels.
        // Exact 12px radius boundary vs 13px outside/inside.
        assert_eq!(handle(200, 88, 144), Some(SelectionHit::Handle(H::Top)));
        assert_eq!(handle(200, 87, 144), None);
        assert_eq!(handle(200, 112, 144), Some(SelectionHit::Handle(H::Top)));
        assert_eq!(handle(200, 113, 144), Some(SelectionHit::Interior));

        assert_eq!(handle(200, 212, 144), Some(SelectionHit::Handle(H::Bottom)));
        assert_eq!(handle(200, 213, 144), None);
        assert_eq!(handle(88, 150, 144), Some(SelectionHit::Handle(H::Left)));
        assert_eq!(handle(87, 150, 144), None);
        assert_eq!(handle(112, 150, 144), Some(SelectionHit::Handle(H::Left)));
        assert_eq!(handle(113, 150, 144), Some(SelectionHit::Interior));
        assert_eq!(handle(312, 150, 144), Some(SelectionHit::Handle(H::Right)));
        assert_eq!(handle(313, 150, 144), None);

        // Same physical offset of 10px (8dp at 120dpi, 6.67dp at 144dpi) behaves differently
        // depending on DPI: within 8dp at dpi=144, outside 8dp at dpi=96.
        assert_eq!(handle(200, 90, 96), None);
        assert_eq!(handle(200, 90, 144), Some(SelectionHit::Handle(H::Top)));
        assert_eq!(handle(200, 92, 96), Some(SelectionHit::Handle(H::Top)));
        assert_eq!(handle(200, 91, 96), None);

        // Deep interior and far outside points.
        assert_eq!(handle(200, 150, 144), Some(SelectionHit::Interior));
        assert_eq!(handle(150, 150, 96), Some(SelectionHit::Interior));
        assert_eq!(handle(50, 50, 144), None);
    }

    #[test]
    fn session_tool_options_default_and_do_not_mutate_committed_annotations() {
        let sel = ScreenRect {
            x: 100,
            y: 100,
            width: 120,
            height: 90,
        };
        let defaults = ToolOptions::default();
        assert_eq!(defaults.color, DEFAULT_ANNOTATION_COLOR);
        assert_eq!(defaults.stroke_width, 3);
        assert_eq!(defaults.rect_fill, RectFill::Outline);
        assert_eq!(defaults.mosaic_block, 12);
        assert_eq!(defaults.font_size, 22);

        let mut edit = OverlayEdit::default();
        assert_eq!(edit.options, defaults);
        edit.set_selection(sel, 1);
        assert_eq!(edit.options, defaults);

        // Configure session options and commit a rect plus a text annotation.
        edit.options.color = [10, 20, 30];
        edit.options.stroke_width = 6;
        edit.options.rect_fill = RectFill::Translucent;
        edit.options.mosaic_block = 20;
        edit.options.font_size = 30;
        let committed_options = edit.options;

        let rect_drag = Drag {
            kind: annotate_drag(Tool::Rect, edit.options),
            monitor: 1,
            start: ScreenPoint { x: 110, y: 110 },
            end: ScreenPoint { x: 160, y: 150 },
        };
        let rect_annotation = rect_drag.annotation(sel).expect("rect drag produces rect");
        assert_eq!(
            rect_annotation,
            crate::Annotation::Rect {
                bounds: ScreenRect {
                    x: 10,
                    y: 10,
                    width: 50,
                    height: 40,
                },
                color: [10, 20, 30],
                stroke_width: 6,
                fill: RectFill::Translucent,
            }
        );
        assert!(edit.push_annotation(rect_annotation));
        assert!(edit.commit_text(ScreenPoint { x: 12, y: 14 }, "first"));

        let committed_snapshot = edit.editor().unwrap().annotations().to_vec();
        assert_eq!(committed_snapshot.len(), 2);

        // Mutating session options afterwards must NOT alter committed style snapshots.
        edit.options.color = [200, 100, 50];
        edit.options.stroke_width = 10;
        edit.options.rect_fill = RectFill::Solid;
        edit.options.mosaic_block = 8;
        edit.options.font_size = 40;

        assert_eq!(
            edit.editor().unwrap().annotations(),
            committed_snapshot.as_slice()
        );

        // Subsequent commits capture the new options without touching earlier ones.
        assert!(edit.commit_text(ScreenPoint { x: 30, y: 40 }, "second"));
        let annotations = edit.editor().unwrap().annotations();
        assert_eq!(annotations.len(), 3);
        assert_eq!(annotations[0..2], committed_snapshot[..]);
        assert!(matches!(
            &annotations[2],
            crate::Annotation::Text { value, color, font_size, .. }
                if value == "second" && *color == [200, 100, 50] && *font_size == 40
        ));

        // Moving the selection shifts geometry while retaining the original styles.
        edit.update_selection(
            ScreenRect {
                x: 130,
                y: 120,
                ..sel
            },
            2,
        );
        assert_eq!(edit.toolbar_monitor, 2);
        let moved = edit.editor().unwrap().annotations();
        assert!(matches!(
            &moved[0],
            crate::Annotation::Rect { bounds, color, stroke_width, fill }
                if *bounds == ScreenRect { x: -20, y: -10, width: 50, height: 40 }
                    && *color == committed_options.color
                    && *stroke_width == 6
                    && *fill == RectFill::Translucent
        ));

        // A brand-new session starts again with default tool options.
        let fresh_session_edit = OverlayEdit::default();
        assert_eq!(fresh_session_edit.options, ToolOptions::default());
    }
}
