use nianova_ext_sdk::{ScreenPoint, ScreenRect, ScreenSnapshot};

pub const DEFAULT_ANNOTATION_COLOR: [u8; 3] = [0xe0, 0x65, 0x5f];
pub const ANNOTATION_COLORS: [(&str, [u8; 3]); 6] = [
    ("珊瑚红", [0xe0, 0x65, 0x5f]),
    ("琥珀橙", [0xf5, 0x9e, 0x0b]),
    ("翠绿", [0x22, 0xc5, 0x5e]),
    ("天蓝", [0x3b, 0x82, 0xf6]),
    ("墨黑", [0x18, 0x18, 0x1b]),
    ("纯白", [0xff, 0xff, 0xff]),
];
pub const STROKE_WIDTH_PRESETS: [(&str, u16); 4] = [("细", 2), ("中", 3), ("粗", 6), ("特粗", 10)];
pub const MOSAIC_BLOCK_PRESETS: [(&str, u16); 3] = [("细", 8), ("中", 12), ("粗", 20)];
pub const TEXT_SIZE_PRESETS: [(&str, u16); 4] = [("小", 16), ("中", 22), ("大", 30), ("特大", 40)];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RectFill {
    #[default]
    Outline,
    Translucent,
    Solid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolOptions {
    pub color: [u8; 3],
    pub stroke_width: u16,
    pub rect_fill: RectFill,
    pub mosaic_block: u16,
    pub font_size: u16,
}

impl Default for ToolOptions {
    fn default() -> Self {
        Self {
            color: DEFAULT_ANNOTATION_COLOR,
            stroke_width: 3,
            rect_fill: RectFill::Outline,
            mosaic_block: 12,
            font_size: 22,
        }
    }
}

/// An annotation in physical pixels relative to the top-left of the selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Annotation {
    Rect {
        bounds: ScreenRect,
        color: [u8; 3],
        stroke_width: u16,
        fill: RectFill,
    },
    Arrow {
        start: ScreenPoint,
        end: ScreenPoint,
        color: [u8; 3],
        stroke_width: u16,
    },
    Brush {
        points: Vec<ScreenPoint>,
        color: [u8; 3],
        stroke_width: u16,
    },
    Mosaic {
        bounds: ScreenRect,
        block_size: u16,
    },
    Text {
        origin: ScreenPoint,
        value: String,
        color: [u8; 3],
        font_size: u16,
    },
}

impl Annotation {
    pub fn translate(&mut self, dx: i32, dy: i32) {
        match self {
            Self::Rect { bounds, .. } | Self::Mosaic { bounds, .. } => {
                bounds.x = bounds.x.saturating_add(dx);
                bounds.y = bounds.y.saturating_add(dy);
            }
            Self::Arrow { start, end, .. } => {
                start.x = start.x.saturating_add(dx);
                start.y = start.y.saturating_add(dy);
                end.x = end.x.saturating_add(dx);
                end.y = end.y.saturating_add(dy);
            }
            Self::Brush { points, .. } => {
                for point in points {
                    point.x = point.x.saturating_add(dx);
                    point.y = point.y.saturating_add(dy);
                }
            }
            Self::Text { origin, .. } => {
                origin.x = origin.x.saturating_add(dx);
                origin.y = origin.y.saturating_add(dy);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionHandle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

/// Current selection and its undoable vector editing history.
#[derive(Clone, Debug)]
pub struct Editor {
    selection: ScreenRect,
    annotations: Vec<Annotation>,
    undone: Vec<Annotation>,
}

impl Editor {
    pub fn new(selection: ScreenRect) -> Self {
        Self {
            selection,
            annotations: Vec::new(),
            undone: Vec::new(),
        }
    }

    pub fn selection(&self) -> ScreenRect {
        self.selection
    }

    pub fn annotations(&self) -> &[Annotation] {
        &self.annotations
    }

    pub fn push(&mut self, annotation: Annotation) {
        self.annotations.push(annotation);
        self.undone.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some(annotation) = self.annotations.pop() else {
            return false;
        };
        self.undone.push(annotation);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(annotation) = self.undone.pop() else {
            return false;
        };
        self.annotations.push(annotation);
        true
    }

    pub fn update_selection(&mut self, new_selection: ScreenRect) {
        let dx = self.selection.x.saturating_sub(new_selection.x);
        let dy = self.selection.y.saturating_sub(new_selection.y);
        for annotation in &mut self.annotations {
            annotation.translate(dx, dy);
        }
        for annotation in &mut self.undone {
            annotation.translate(dx, dy);
        }
        self.selection = new_selection;
    }
}

pub(crate) fn desktop_envelope(desktop: &ScreenSnapshot) -> Option<(i64, i64, i64, i64)> {
    let mut monitors = desktop.frames().iter().map(|frame| frame.monitor().bounds);
    let first = monitors.next()?;
    let (mut left, mut top) = (i64::from(first.x), i64::from(first.y));
    let (mut right, mut bottom) = (right_edge(first), bottom_edge(first));
    for monitor in monitors {
        left = left.min(i64::from(monitor.x));
        top = top.min(i64::from(monitor.y));
        right = right.max(right_edge(monitor));
        bottom = bottom.max(bottom_edge(monitor));
    }
    Some((left, top, right, bottom))
}

fn intersects_desktop(desktop: &ScreenSnapshot, rect: ScreenRect) -> bool {
    desktop
        .frames()
        .iter()
        .any(|frame| intersection(rect, frame.monitor().bounds).is_some())
}

/// Normalizes a drag and clips it to the desktop envelope in physical pixels.
pub fn selection_from_drag(
    desktop: &ScreenSnapshot,
    start: ScreenPoint,
    end: ScreenPoint,
) -> Option<ScreenRect> {
    let (left, top, right, bottom) = desktop_envelope(desktop)?;
    let rect = from_edges(
        left.max(i64::from(start.x.min(end.x))),
        top.max(i64::from(start.y.min(end.y))),
        right.min(i64::from(start.x.max(end.x))),
        bottom.min(i64::from(start.y.max(end.y))),
    )?;
    rect.checked_capture_pixels().ok()?;
    intersects_desktop(desktop, rect).then_some(rect)
}

pub fn resize_selection(
    desktop: &ScreenSnapshot,
    initial: ScreenRect,
    handle: SelectionHandle,
    current: ScreenPoint,
) -> Option<ScreenRect> {
    let (env_left, env_top, env_right, env_bottom) = desktop_envelope(desktop)?;
    let (mut left, mut top) = (i64::from(initial.x), i64::from(initial.y));
    let (mut right, mut bottom) = (right_edge(initial), bottom_edge(initial));
    let cx = i64::from(current.x);
    let cy = i64::from(current.y);
    match handle {
        SelectionHandle::TopLeft => {
            left = cx;
            top = cy;
        }
        SelectionHandle::Top => top = cy,
        SelectionHandle::TopRight => {
            right = cx;
            top = cy;
        }
        SelectionHandle::Right => right = cx,
        SelectionHandle::BottomRight => {
            right = cx;
            bottom = cy;
        }
        SelectionHandle::Bottom => bottom = cy,
        SelectionHandle::BottomLeft => {
            left = cx;
            bottom = cy;
        }
        SelectionHandle::Left => left = cx,
    }
    let (min_x, max_x) = (left.min(right), left.max(right));
    let (min_y, max_y) = (top.min(bottom), top.max(bottom));
    let rect = from_edges(
        env_left.max(min_x),
        env_top.max(min_y),
        env_right.min(max_x),
        env_bottom.min(max_y),
    )?;
    rect.checked_capture_pixels().ok()?;
    intersects_desktop(desktop, rect).then_some(rect)
}

pub fn move_selection(
    desktop: &ScreenSnapshot,
    initial: ScreenRect,
    delta_x: i32,
    delta_y: i32,
) -> Option<ScreenRect> {
    let (env_left, env_top, env_right, env_bottom) = desktop_envelope(desktop)?;
    let width = i64::from(initial.width);
    let height = i64::from(initial.height);
    if width == 0 || height == 0 {
        return None;
    }
    let max_x = (env_right - width).max(env_left);
    let max_y = (env_bottom - height).max(env_top);
    let x = i64::from(initial.x)
        .saturating_add(i64::from(delta_x))
        .clamp(env_left, max_x);
    let y = i64::from(initial.y)
        .saturating_add(i64::from(delta_y))
        .clamp(env_top, max_y);
    let rect = from_edges(x, y, x + width, y + height)?;
    rect.checked_capture_pixels().ok()?;
    intersects_desktop(desktop, rect).then_some(rect)
}

pub(crate) fn right_edge(rect: ScreenRect) -> i64 {
    i64::from(rect.x) + i64::from(rect.width)
}

pub(crate) fn bottom_edge(rect: ScreenRect) -> i64 {
    i64::from(rect.y) + i64::from(rect.height)
}

pub(crate) fn from_edges(left: i64, top: i64, right: i64, bottom: i64) -> Option<ScreenRect> {
    if left >= right || top >= bottom {
        return None;
    }
    Some(ScreenRect {
        x: i32::try_from(left).ok()?,
        y: i32::try_from(top).ok()?,
        width: u32::try_from(right - left).ok()?,
        height: u32::try_from(bottom - top).ok()?,
    })
}

pub(crate) fn intersection(a: ScreenRect, b: ScreenRect) -> Option<ScreenRect> {
    from_edges(
        i64::from(a.x.max(b.x)),
        i64::from(a.y.max(b.y)),
        right_edge(a).min(right_edge(b)),
        bottom_edge(a).min(bottom_edge(b)),
    )
}
