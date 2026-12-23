use nianlai_ext_sdk::{ScreenPoint, ScreenRect, ScreenSnapshot};

/// An annotation in physical pixels relative to the top-left of the selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Annotation {
    Rect {
        bounds: ScreenRect,
    },
    Arrow {
        start: ScreenPoint,
        end: ScreenPoint,
    },
    Brush {
        points: Vec<ScreenPoint>,
    },
    Mosaic {
        bounds: ScreenRect,
    },
    Text {
        origin: ScreenPoint,
        value: String,
    },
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
}

/// Normalizes a drag and clips it to the desktop envelope in physical pixels.
pub fn selection_from_drag(
    desktop: &ScreenSnapshot,
    start: ScreenPoint,
    end: ScreenPoint,
) -> Option<ScreenRect> {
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
    let rect = from_edges(
        left.max(i64::from(start.x.min(end.x))),
        top.max(i64::from(start.y.min(end.y))),
        right.min(i64::from(start.x.max(end.x))),
        bottom.min(i64::from(start.y.max(end.y))),
    )?;
    rect.checked_capture_pixels().ok()?;
    desktop
        .frames()
        .iter()
        .any(|frame| intersection(rect, frame.monitor().bounds).is_some())
        .then_some(rect)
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
