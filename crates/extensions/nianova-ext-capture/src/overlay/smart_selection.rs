use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::App;
use nianova_ext_sdk::{
    DetectedWindow, ScreenPoint, ScreenRect, ScreenSnapshot, WindowRegion, WindowRegionKind,
    WindowRegionStage,
};

use super::{
    CaptureWindows, OverlaySession, contains, dpi_scale, frontmost_window_at, intersection,
    monitor_at, nearby_rects, substantial_pane, within_hover_margin,
};

const MAX_CACHED_PROBES: usize = 16;
const PROBE_RETRY: Duration = Duration::from_millis(450);

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProbeKey {
    window: DetectedWindow,
    monitor: u64,
    cell: (i32, i32),
}

impl ProbeKey {
    fn at(desktop: &ScreenSnapshot, point: ScreenPoint) -> Option<Self> {
        let window = frontmost_window_at(desktop, point).filter(|window| window.id != 0)?;
        let monitor = monitor_at(desktop, point)?;
        let edge = (32.0 * dpi_scale(monitor)).round().max(1.0) as i32;
        Some(Self {
            window,
            monitor: monitor.id,
            cell: (
                point.x.saturating_sub(window.bounds.x).div_euclid(edge),
                point.y.saturating_sub(window.bounds.y).div_euclid(edge),
            ),
        })
    }
}

struct CachedProbe {
    key: ProbeKey,
    point: ScreenPoint,
    native: Vec<WindowRegion>,
    accessibility: Vec<WindowRegion>,
    visual: Option<(ScreenRect, u8)>,
    retry_at: Option<Instant>,
    retried: bool,
}

impl CachedProbe {
    fn applies_to(&self, point: ScreenPoint, dpi: u32) -> bool {
        let crossed =
            |bounds| contains(bounds, self.point) && !within_hover_margin(bounds, point, dpi);
        !self.visual.is_some_and(|(bounds, _)| crossed(bounds))
            && !self
                .native
                .iter()
                .chain(&self.accessibility)
                .any(|&region| {
                    preference(region, self.key.window.bounds, dpi).is_some()
                        && crossed(region.bounds)
                })
    }
}

#[derive(Default)]
pub(super) struct ProbeCache {
    running: bool,
    entries: Vec<CachedProbe>,
}

impl ProbeCache {
    fn begin(&mut self, key: ProbeKey, point: ScreenPoint, dpi: u32) -> bool {
        if self.running {
            return false;
        }
        let existing = self
            .entries
            .iter()
            .rposition(|entry| entry.key == key && entry.applies_to(point, dpi));
        if let Some(index) = existing {
            let entry = &self.entries[index];
            if entry.retry_at.is_none_or(|retry| Instant::now() < retry) {
                return false;
            }
            let mut entry = self.entries.remove(index);
            entry.point = point;
            entry.retried = true;
            self.entries.push(entry);
        } else {
            if self.entries.len() == MAX_CACHED_PROBES {
                self.entries.remove(0);
            }
            self.entries.push(CachedProbe {
                key,
                point,
                native: Vec::new(),
                accessibility: Vec::new(),
                visual: None,
                retry_at: Some(Instant::now()),
                retried: false,
            });
        }
        self.running = true;
        true
    }

    fn current(&mut self, key: ProbeKey) -> Option<&mut CachedProbe> {
        self.entries.last_mut().filter(|entry| entry.key == key)
    }
}

impl OverlaySession {
    pub(super) fn ensure_window_regions_probed(
        self: &Arc<Self>,
        owner: &Arc<CaptureWindows>,
        point: ScreenPoint,
        cx: &mut App,
    ) {
        let Some(key) = ProbeKey::at(&self.desktop, point) else {
            return;
        };
        let dpi = monitor_at(&self.desktop, point).map_or(96, |monitor| monitor.dpi);
        let mut edit = self.edit.lock();
        if edit.closed
            || edit.drag.is_some()
            || edit.editor.is_some()
            || !self.runtime.is_active()
            || edit.window_regions.contains_key(&key.window.id)
            || !edit.probes.begin(key, point, dpi)
        {
            return;
        }
        drop(edit);

        let owner = Arc::downgrade(owner);
        let session = Arc::downgrade(self);
        let desktop = Arc::clone(&self.desktop);
        let backend = Arc::clone(&self.runtime.screen_capture);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |cx| {
            let mut visual_search = None;
            for stage in [WindowRegionStage::Native, WindowRegionStage::Accessibility] {
                let backend = Arc::clone(&backend);
                let mut regions = executor
                    .spawn(async move {
                        backend
                            .probe_window_regions(key.window.id, key.window.bounds, point, stage)
                            .unwrap_or_default()
                    })
                    .await;
                regions.truncate(48);
                let legacy = stage == WindowRegionStage::Native
                    && !regions.is_empty()
                    && regions.iter().all(|region| region.depth == 0);
                let proceed = cx.update(|cx| {
                    let (Some(session), Some(owner)) = (session.upgrade(), owner.upgrade()) else {
                        return false;
                    };
                    let mut edit = session.edit.lock();
                    if edit.closed || edit.editor.is_some() || !session.runtime.is_active() {
                        return false;
                    }
                    let Some(pos) = edit.hover_pos else {
                        return false;
                    };
                    let hover = ProbeKey::at(&desktop, pos);
                    if legacy && hover.is_some_and(|hover| hover.window == key.window) {
                        if edit.window_regions.len() == MAX_CACHED_PROBES {
                            edit.window_regions.clear();
                        }
                        edit.window_regions.insert(
                            key.window.id,
                            regions.into_iter().map(|region| region.bounds).collect(),
                        );
                    } else if hover == Some(key) {
                        if let Some(entry) = edit.probes.current(key) {
                            match stage {
                                WindowRegionStage::Native => entry.native = regions,
                                WindowRegionStage::Accessibility => {
                                    visual_search = choose_visual_search(
                                        &regions,
                                        key.window.bounds,
                                        dpi,
                                        point,
                                    );
                                    entry.accessibility = regions;
                                    if visual_search.is_none() {
                                        entry.visual = None;
                                        entry.retry_at = None;
                                    }
                                }
                            }
                            if !entry.applies_to(pos, dpi) {
                                return false;
                            }
                        }
                    } else {
                        return false;
                    }
                    if edit.drag.is_none() && edit.update_hover(&desktop) {
                        drop(edit);
                        owner.refresh_overlays(cx);
                    }
                    !legacy
                });
                if !proceed {
                    visual_search = None;
                    break;
                }
            }

            let visual = if let Some(search) = visual_search {
                let desktop = Arc::clone(&desktop);
                executor
                    .spawn(async move { search.find(&desktop, key.window.bounds, point) })
                    .await
            } else {
                None
            };
            let retry = cx.update(|cx| {
                let (Some(session), Some(owner)) = (session.upgrade(), owner.upgrade()) else {
                    return None;
                };
                let mut edit = session.edit.lock();
                edit.probes.running = false;
                if edit.closed || edit.editor.is_some() || !session.runtime.is_active() {
                    return None;
                }
                let pos = edit.hover_pos?;
                if ProbeKey::at(&desktop, pos) != Some(key) {
                    drop(edit);
                    session.ensure_window_regions_probed(&owner, pos, cx);
                    return None;
                }
                let legacy = edit.window_regions.contains_key(&key.window.id);
                let mut retry = None;
                if let Some(entry) = edit.probes.current(key) {
                    if let Some(deadline) = &mut entry.retry_at {
                        *deadline = Instant::now() + PROBE_RETRY;
                        if !legacy && !entry.retried {
                            retry = Some(*deadline);
                        }
                    }
                    if visual_search.is_some() {
                        entry.visual = visual;
                    }
                    if !legacy && !entry.applies_to(pos, dpi) {
                        drop(edit);
                        session.ensure_window_regions_probed(&owner, pos, cx);
                        return None;
                    }
                }
                if edit.drag.is_none() && edit.update_hover(&desktop) {
                    drop(edit);
                    owner.refresh_overlays(cx);
                }
                retry
            });
            if let Some(deadline) = retry {
                executor
                    .timer(deadline.saturating_duration_since(Instant::now()))
                    .await;
                cx.update(|cx| {
                    let (Some(session), Some(owner)) = (session.upgrade(), owner.upgrade()) else {
                        return;
                    };
                    let point = session.edit.lock().hover_pos;
                    if let Some(point) =
                        point.filter(|&point| ProbeKey::at(&desktop, point) == Some(key))
                    {
                        session.ensure_window_regions_probed(&owner, point, cx);
                    }
                });
            }
        })
        .detach();
    }
}

fn area(bounds: ScreenRect) -> u64 {
    u64::from(bounds.width) * u64::from(bounds.height)
}

// The geometry gates also filter single-line Edit controls and small list popups.
fn preference(region: WindowRegion, window: ScreenRect, dpi: u32) -> Option<u8> {
    let scale = dpi as f32 / 96.0;
    let min_width = (96.0 * scale).round() as u32;
    let min_height = (100.0 * scale).round() as u32;
    let bounds = region.bounds;
    let large = bounds.width >= min_width
        && bounds.height >= min_height
        && area(bounds) >= area(window).div_ceil(20);
    if !large {
        return None;
    }
    match region.kind {
        WindowRegionKind::Control => None,
        WindowRegionKind::Editor => Some(0),
        WindowRegionKind::List => Some(u8::from(region.scrollable != Some(true))),
        WindowRegionKind::Pane if region.scrollable == Some(true) => Some(0),
        WindowRegionKind::Pane
            if bounds.width <= window.width / 3 && bounds.height >= window.height / 2 =>
        {
            Some(0)
        }
        WindowRegionKind::Document => Some(2),
        WindowRegionKind::Pane => Some(4),
    }
}

#[derive(Clone, Copy)]
enum VisualSearch {
    Window,
    Columns {
        scope: ScreenRect,
        whole_window_fallback: bool,
    },
}

impl VisualSearch {
    fn find(
        self,
        desktop: &ScreenSnapshot,
        window: ScreenRect,
        point: ScreenPoint,
    ) -> Option<(ScreenRect, u8)> {
        match self {
            Self::Window => visual_pane(desktop, window, point).map(|bounds| (bounds, 3)),
            Self::Columns {
                scope,
                whole_window_fallback,
            } => visual_column(desktop, scope, point)
                .map(|bounds| (bounds, 0))
                .or_else(|| {
                    if whole_window_fallback {
                        visual_pane(desktop, window, point).map(|bounds| (bounds, 3))
                    } else {
                        None
                    }
                }),
        }
    }
}

fn choose_visual_search(
    regions: &[WindowRegion],
    window: ScreenRect,
    dpi: u32,
    point: ScreenPoint,
) -> Option<VisualSearch> {
    let hits = regions
        .iter()
        .copied()
        .filter_map(|region| {
            let bounds = intersection(window, region.bounds)?;
            (contains(bounds, point) && !nearby_rects(bounds, window))
                .then_some(WindowRegion { bounds, ..region })
        })
        .filter_map(|region| Some((preference(region, window, dpi)?, region)));
    let Some((priority, best)) = hits.min_by_key(|(priority, region)| {
        (
            *priority,
            area(region.bounds),
            std::cmp::Reverse(region.depth),
        )
    }) else {
        return Some(VisualSearch::Window);
    };
    let bounds = best.bounds;
    // Some providers report a single text surface for an entire split view.
    // Only large shared surfaces are refined. Smaller semantic panes keep their bounds.
    if best.kind != WindowRegionKind::List
        && u64::from(bounds.width) * 20 >= u64::from(window.width) * 9
        && bounds.height >= window.height / 2
    {
        let vertical_margin = (u64::from(dpi.max(96)) * 12).div_ceil(96);
        let aligned_parents = regions
            .iter()
            .filter(|region| {
                matches!(
                    region.kind,
                    WindowRegionKind::Pane | WindowRegionKind::Document
                )
            })
            .filter_map(|region| intersection(region.bounds, window))
            .filter(|&parent| {
                parent.x <= bounds.x
                    && super::right_edge(parent) >= super::right_edge(bounds)
                    && i64::from(parent.y).abs_diff(i64::from(bounds.y)) <= vertical_margin
                    && super::bottom_edge(parent).abs_diff(super::bottom_edge(bounds))
                        <= vertical_margin
            });
        let mut scope = bounds;
        let mut independent = false;
        for parent in aligned_parents {
            if u64::from(parent.width) * 4 > u64::from(bounds.width) * 5 {
                independent = true;
            } else if parent.width > scope.width {
                scope = parent;
            }
        }
        if !independent || best.kind == WindowRegionKind::Document || priority >= 4 {
            return Some(VisualSearch::Columns {
                scope,
                whole_window_fallback: priority >= 4,
            });
        }
    }
    (priority >= 4).then_some(VisualSearch::Window)
}

pub(super) fn detected_panes(
    probes: &ProbeCache,
    window: DetectedWindow,
    monitor: u64,
    dpi: u32,
    point: ScreenPoint,
) -> (Vec<ScreenRect>, Option<ScreenRect>) {
    let mut hits = Vec::new();
    for entry in probes.entries.iter().rev() {
        if entry.key.window != window || entry.key.monitor != monitor {
            continue;
        }
        for region in entry.native.iter().chain(&entry.accessibility) {
            let Some(bounds) = intersection(window.bounds, region.bounds) else {
                continue;
            };
            if !contains(bounds, point) || nearby_rects(bounds, window.bounds) {
                continue;
            }
            let region = WindowRegion { bounds, ..*region };
            hits.push((bounds, preference(region, window.bounds, dpi), region.depth));
        }
        if let Some((bounds, priority)) =
            entry.visual.filter(|&(bounds, _)| contains(bounds, point))
        {
            hits.push((bounds, Some(priority), 0));
        }
    }
    hits.sort_by_key(|&(bounds, priority, depth)| {
        (
            priority.unwrap_or(u8::MAX),
            area(bounds),
            std::cmp::Reverse(depth),
        )
    });
    let preferred = hits
        .first()
        .and_then(|&(bounds, priority, _)| priority.map(|_| bounds));
    let mut panes = Vec::new();
    for (bounds, _, _) in hits {
        if !panes.iter().any(|&previous| nearby_rects(previous, bounds)) {
            panes.push(bounds);
        }
    }
    panes.sort_by_key(|&bounds| area(bounds));
    (panes, preferred)
}

fn visual_pane(
    desktop: &ScreenSnapshot,
    window: ScreenRect,
    point: ScreenPoint,
) -> Option<ScreenRect> {
    let (scale, pixel) = frozen_pixels(desktop, window, point)?;
    let x_end = window.x + window.width as i32;
    let y_end = window.y + window.height as i32;
    let min_width = (100.0 * scale).round() as i32;
    let min_height = (130.0 * scale).round() as i32;
    let x_edges = split_edges(window.x, x_end, point.x, min_width, |x| {
        continuous_edge(x, window.y, y_end, point.y, pixel)
    });
    let rows_at = |(left, right)| {
        split_edges(window.y, y_end, point.y, min_height, |y| {
            continuous_edge(y, left, right, point.x, |y, x| pixel(x, y))
        })
    };
    let mut y_edges = rows_at(x_edges);
    // A vertical workspace divider may begin below a shared toolbar.
    let mut x_edges = split_edges(window.x, x_end, point.x, min_width, |x| {
        continuous_edge(x, y_edges.0, y_edges.1, point.y, pixel)
    });

    // A narrow box cropped on both axes can be a colored strip inside one pane.
    // Keep its sides only where there is a continuous divider. Recheck the
    // horizontal cuts on the wider area so a strip's endpoints cannot survive.
    let (left, right) = x_edges;
    let narrow_interior = left != window.x
        && right != x_end
        && (right - left) as u64 * 4 < u64::from(window.width)
        && y_edges != (window.y, y_end);
    if narrow_interior {
        let has_divider = |x| {
            edge_evidence(x, y_edges.0, y_edges.1, point.y, pixel) == Some(EdgeEvidence::Divider)
        };
        if !has_divider(left) || !has_divider(right) {
            x_edges = split_edges(window.x, x_end, point.x, min_width, |x| {
                (x <= left || x >= right) && has_divider(x)
            });
            y_edges = rows_at(x_edges);
        }
    }
    let pane = ScreenRect {
        x: x_edges.0,
        y: y_edges.0,
        width: (x_edges.1 - x_edges.0) as u32,
        height: (y_edges.1 - y_edges.0) as u32,
    };
    (!nearby_rects(window, pane)
        && pane.width >= min_width as u32
        && pane.height >= min_height as u32
        && area(pane) >= area(window).div_ceil(16)
        && (substantial_pane(pane, window) || x_edges != (window.x, x_end)))
        .then_some(pane)
}

fn visual_column(
    desktop: &ScreenSnapshot,
    scope: ScreenRect,
    point: ScreenPoint,
) -> Option<ScreenRect> {
    let (scale, pixel) = frozen_pixels(desktop, scope, point)?;
    let min_width = (144.0 * scale).round() as i32;
    let x_end = scope.x + scope.width as i32;
    let y_end = scope.y + scope.height as i32;
    let (left, right) = split_edges(scope.x, x_end, point.x, min_width, |x| {
        x - scope.x >= min_width
            && x_end - x >= min_width
            && continuous_edge(x, scope.y, y_end, point.y, pixel)
    });
    if (left, right) == (scope.x, x_end) || right - left < min_width {
        return None;
    }
    Some(ScreenRect {
        x: left,
        width: (right - left) as u32,
        ..scope
    })
}

fn frozen_pixels(
    desktop: &ScreenSnapshot,
    scope: ScreenRect,
    point: ScreenPoint,
) -> Option<(f32, impl Fn(i32, i32) -> [u8; 3] + Copy + '_)> {
    let frame = desktop
        .frames()
        .iter()
        .find(|frame| contains(frame.monitor().bounds, point))?;
    let monitor = frame.monitor();
    if intersection(monitor.bounds, scope) != Some(scope) {
        return None;
    }
    let pixel = move |x: i32, y: i32| {
        let offset = (y - monitor.bounds.y) as usize * monitor.bounds.width as usize
            + (x - monitor.bounds.x) as usize;
        let rgb = &frame.rgba()[offset * 4..offset * 4 + 3];
        [rgb[0], rgb[1], rgb[2]]
    };
    Some((dpi_scale(monitor), pixel))
}

fn split_edges(
    start: i32,
    end: i32,
    pointer: i32,
    minimum_pane: i32,
    edge: impl Fn(i32) -> bool,
) -> (i32, i32) {
    const MAX_SCAN: i32 = 4096;
    let inside = |position| (start.saturating_add(8)..end.saturating_sub(8)).contains(&position);
    let left = (start.max(pointer.saturating_sub(MAX_SCAN))..=pointer)
        .rev()
        .find(|&position| {
            inside(position) && position <= end.saturating_sub(minimum_pane) && edge(position)
        })
        .unwrap_or(start);
    let right = (pointer.saturating_add(1)..end.min(pointer.saturating_add(MAX_SCAN)))
        .find(|&position| {
            inside(position) && position >= left.saturating_add(minimum_pane) && edge(position)
        })
        .unwrap_or(end);
    (left, right)
}

fn continuous_edge(
    boundary: i32,
    start: i32,
    end: i32,
    pointer: i32,
    pixel: impl Fn(i32, i32) -> [u8; 3],
) -> bool {
    edge_evidence(boundary, start, end, pointer, pixel).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EdgeEvidence {
    Background,
    Divider,
}

fn edge_evidence(
    boundary: i32,
    start: i32,
    end: i32,
    pointer: i32,
    pixel: impl Fn(i32, i32) -> [u8; 3],
) -> Option<EdgeEvidence> {
    let span = end - start;
    if span < 100 || !(start..end).contains(&pointer) {
        return None;
    }
    let delta = |a: [u8; 3], b: [u8; 3]| {
        a.into_iter()
            .zip(b)
            .map(|(a, b)| a.abs_diff(b))
            .max()
            .unwrap_or(0)
    };
    let center = pixel(boundary, pointer);
    let left = pixel(boundary - 2, pointer);
    let right = pixel(boundary + 2, pointer);
    let color_split = delta(left, right) >= 12;
    let thin_line = delta(center, left).min(delta(center, right)) >= 14;
    if !color_split && !thin_line {
        return None;
    }
    let matches_line =
        |middle, a, b| delta(middle, center) <= 6 && delta(middle, a).min(delta(middle, b)) >= 14;
    let mut split_samples = 0;
    let mut line_samples = 0;
    for i in 1..=15 {
        let along = start + (span * i).div_euclid(16);
        let a = pixel(boundary - 2, along);
        let b = pixel(boundary + 2, along);
        let middle = pixel(boundary, along);
        split_samples += u8::from(
            color_split
                && delta(a, left) <= 8
                && delta(b, right) <= 8
                && delta(a, pixel(boundary - 5, along)) <= 6
                && delta(b, pixel(boundary + 5, along)) <= 6,
        );
        line_samples += u8::from(thin_line && matches_line(middle, a, b));
    }
    // A narrow divider needs support at both ends. A long indentation guide
    // can match every interior sample while stopping short of the pane edges.
    let supported_end = |at, direction| {
        [2, 6, 12]
            .into_iter()
            .filter(|offset| {
                let along = at + direction * offset;
                matches_line(
                    pixel(boundary, along),
                    pixel(boundary - 2, along),
                    pixel(boundary + 2, along),
                )
            })
            .count()
            >= 2
    };
    if line_samples >= 14 && supported_end(start, 1) && supported_end(end - 1, -1) {
        Some(EdgeEvidence::Divider)
    } else {
        (split_samples >= 13).then_some(EdgeEvidence::Background)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::OverlayEdit;
    use nianova_ext_sdk::{ScreenFrame, ScreenMonitor};

    fn rect(x: i32, y: i32, width: u32, height: u32) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn region(
        bounds: ScreenRect,
        kind: WindowRegionKind,
        depth: u8,
        scrollable: bool,
    ) -> WindowRegion {
        WindowRegion {
            bounds,
            kind,
            depth,
            scrollable: Some(scrollable),
        }
    }

    fn frame(id: u64, bounds: ScreenRect, dpi: u32, color: impl Fn(i32, i32) -> u8) -> ScreenFrame {
        let mut rgba = Vec::with_capacity(bounds.checked_capture_pixels().unwrap() * 4);
        for y in bounds.y..bounds.y + bounds.height as i32 {
            for x in bounds.x..bounds.x + bounds.width as i32 {
                let value = color(x, y);
                rgba.extend([value, value, value, 255]);
            }
        }
        ScreenFrame::new(ScreenMonitor { id, bounds, dpi }, rgba).unwrap()
    }

    fn replay_hover(
        desktop: &ScreenSnapshot,
        point: ScreenPoint,
        native: &[WindowRegion],
        accessibility: &[WindowRegion],
    ) -> ScreenRect {
        let key = ProbeKey::at(desktop, point).unwrap();
        let dpi = monitor_at(desktop, point).unwrap().dpi;
        let mut edit = OverlayEdit {
            hover_pos: Some(point),
            ..Default::default()
        };
        assert!(edit.probes.begin(key, point, dpi));
        let entry = edit.probes.current(key).unwrap();
        entry.native = native.to_vec();
        entry.accessibility = accessibility.to_vec();
        entry.visual = choose_visual_search(accessibility, key.window.bounds, dpi, point)
            .and_then(|search| search.find(desktop, key.window.bounds, point));
        edit.update_hover(desktop);
        edit.hovered_window.unwrap()
    }

    fn vscode_text_fixture(color: impl Fn(i32, i32) -> u8) -> ScreenSnapshot {
        let bounds = rect(379, 158, 1802, 1127);
        ScreenSnapshot::with_windows(
            vec![frame(1, bounds, 120, color)],
            ScreenPoint { x: 1027, y: 653 },
            vec![DetectedWindow::with_id(41, bounds)],
        )
        .unwrap()
    }

    #[test]
    fn vscode_independent_text_and_scroll_pane_beat_shared_wrappers() {
        use WindowRegionKind::{Control, Editor, List, Pane};

        let desktop = vscode_text_fixture(|_, _| 32);
        let workspace = region(rect(820, 201, 985, 1045), Pane, 11, false);
        let editor_group = region(rect(821, 270, 983, 975), Pane, 12, false);
        let left_text = region(rect(821, 270, 429, 974), Editor, 13, false);
        let right_text = region(rect(1294, 270, 473, 974), Editor, 13, false);
        let right_pane = region(rect(1294, 270, 473, 975), Pane, 14, true);
        let list = region(rect(441, 277, 372, 898), List, 11, false);
        let row = region(rect(446, 580, 362, 28), Control, 12, false);
        let scrollbar = region(rect(1249, 270, 45, 975), Pane, 13, true);
        for (point, candidates, expected) in [
            (ScreenPoint { x: 631, y: 586 }, vec![list, row], list.bounds),
            (
                ScreenPoint { x: 1027, y: 653 },
                vec![workspace, editor_group, left_text],
                left_text.bounds,
            ),
            (
                ScreenPoint { x: 1568, y: 653 },
                vec![workspace, editor_group, right_text],
                right_text.bounds,
            ),
            (
                ScreenPoint { x: 1568, y: 653 },
                vec![workspace, editor_group, scrollbar, right_pane],
                right_pane.bounds,
            ),
        ] {
            assert_eq!(
                replay_hover(&desktop, point, &[], &candidates),
                expected,
                "{point:?}"
            );
        }
    }

    fn vscode_merged_candidates() -> [WindowRegion; 3] {
        use WindowRegionKind::{Editor, Pane};
        [
            region(rect(820, 201, 985, 1045), Pane, 11, false),
            region(rect(821, 270, 983, 975), Pane, 12, false),
            region(rect(893, 270, 873, 974), Editor, 13, false),
        ]
    }

    #[test]
    fn vscode_merged_text_uses_real_divider_and_ignores_broken_indent_guides() {
        let desktop = vscode_text_fixture(|x, y| {
            if (270..1245).contains(&y) && x == 1294 {
                78
            } else if (x == 1130 || x == 1460) && y % 80 < 45 {
                53
            } else {
                32
            }
        });
        let candidates = vscode_merged_candidates();
        let left = replay_hover(&desktop, ScreenPoint { x: 1027, y: 653 }, &[], &candidates);
        let right = replay_hover(&desktop, ScreenPoint { x: 1568, y: 653 }, &[], &candidates);
        assert_eq!(left, rect(821, 270, 473, 975));
        assert_eq!(right, rect(1294, 270, 510, 975));
    }

    #[test]
    fn vscode_unsplit_text_does_not_promote_long_indent_guide_to_divider() {
        let desktop = vscode_text_fixture(|x, y| {
            // An expanded block can span every interior sample in the viewport.
            if x == 1294 && (294..1221).contains(&y) {
                53
            } else {
                32
            }
        });
        let candidates = vscode_merged_candidates();
        let expected = candidates[2].bounds;
        for x in [1027, 1568] {
            let point = ScreenPoint { x, y: 653 };
            assert_eq!(
                replay_hover(&desktop, point, &[], &candidates),
                expected,
                "{point:?}"
            );
        }
    }

    #[test]
    fn chrome_logged_scroll_panes_beat_document_and_row_controls() {
        use WindowRegionKind::{Control, Document, List, Pane};

        let window = rect(108, 69, 1359, 981);
        let desktop = ScreenSnapshot::with_windows(
            vec![frame(1, window, 120, |_, _| 245)],
            ScreenPoint { x: 773, y: 687 },
            vec![DetectedWindow::with_id(42, window)],
        )
        .unwrap();
        let native = region(rect(109, 177, 1358, 872), Pane, 1, false);
        let document = region(rect(109, 178, 1358, 871), Document, 7, false);
        let body = region(rect(394, 178, 775, 871), Pane, 9, true);
        let nested = region(rect(434, 483, 671, 271), Pane, 10, true);
        let nested_list = region(rect(454, 593, 612, 161), List, 11, false);
        let row = region(rect(504, 668, 562, 26), Control, 12, false);
        let sidebar = region(rect(109, 178, 286, 871), Pane, 9, true);
        let sidebar_list = region(rect(124, 282, 232, 767), List, 10, false);
        let sidebar_row = region(rect(174, 557, 182, 26), Control, 11, false);
        for (point, candidates, expected) in [
            (
                ScreenPoint { x: 678, y: 471 },
                vec![document, body],
                body.bounds,
            ),
            (
                ScreenPoint { x: 773, y: 687 },
                vec![document, body, nested, nested_list, row],
                nested.bounds,
            ),
            (
                ScreenPoint { x: 257, y: 569 },
                vec![document, sidebar, sidebar_list, sidebar_row],
                sidebar.bounds,
            ),
        ] {
            assert_eq!(
                replay_hover(&desktop, point, &[native], &candidates),
                expected,
                "{point:?}"
            );
        }
    }

    #[test]
    fn browser_and_vscode_semantic_layout_hits() {
        use WindowRegionKind::{Control, Document, Editor, List, Pane};

        let browser = rect(-1880, -160, 1800, 1050);
        let vscode = rect(30, 24, 1720, 980);
        let browser_doc = rect(-1535, -60, 1430, 925);
        let browser_list = rect(-1360, 170, 650, 570);
        let browser_sidebar = rect(-1860, -60, 315, 925);
        let address_bar = rect(-1630, -124, 1150, 42);
        let explorer = rect(78, 80, 305, 895);
        let editor = rect(384, 80, 920, 618);
        let editor_split = rect(1304, 80, 415, 618);
        let terminal = rect(384, 698, 1335, 277);
        let command_palette = rect(670, 100, 420, 80);
        let browser_regions = [
            region(browser_doc, Document, 3, true),
            region(browser_list, List, 7, true),
            region(browser_sidebar, Pane, 4, false),
            region(address_bar, Editor, 5, false),
            region(rect(-1500, 12, 62, 46), Control, 8, false),
        ];
        let code_regions = [
            region(explorer, List, 5, true),
            region(editor, Editor, 5, true),
            region(editor_split, Editor, 5, true),
            region(terminal, Pane, 6, true),
            region(command_palette, List, 7, true),
        ];
        let cover = rect(900, 440, 190, 140);
        let desktop = ScreenSnapshot::with_windows(
            vec![
                frame(1, rect(-1920, -180, 1920, 1080), 144, |_, _| 100),
                frame(2, rect(0, 0, 1920, 1080), 96, |_, _| 100),
            ],
            ScreenPoint { x: -1465, y: 30 },
            vec![
                DetectedWindow::with_id(3, cover),
                DetectedWindow::with_id(1, browser),
                DetectedWindow::with_id(2, vscode),
            ],
        )
        .unwrap();
        let mut edit = OverlayEdit::default();
        let cases = [
            ("browser body over link", -1465, 30, browser_doc),
            ("browser nested list", -1220, 430, browser_list),
            ("browser sidebar", -1710, 430, browser_sidebar),
            ("browser address bar filtered", -1100, -108, browser),
            ("VS Code explorer", 220, 510, explorer),
            ("VS Code editor below palette", 800, 136, editor),
            ("VS Code split editor", 1500, 520, editor_split),
            ("VS Code terminal", 720, 820, terminal),
            ("overlapping front window", 965, 520, cover),
            ("no window on display", 1880, 1050, rect(0, 0, 1920, 1080)),
        ];
        for &(_, x, y, _) in &cases {
            let point = ScreenPoint { x, y };
            let Some(key) = ProbeKey::at(&desktop, point) else {
                continue;
            };
            let monitor = monitor_at(&desktop, point).unwrap();
            assert!(edit.probes.begin(key, point, monitor.dpi));
            edit.probes.current(key).unwrap().accessibility = match key.window.id {
                1 => browser_regions.to_vec(),
                2 => code_regions.to_vec(),
                _ => Vec::new(),
            };
            edit.probes.running = false;
        }
        let mut timings = Vec::with_capacity(cases.len() * 100);
        for _ in 0..100 {
            for (name, x, y, expected) in cases {
                edit.hover_pos = Some(ScreenPoint { x, y });
                let start = Instant::now();
                edit.update_hover(&desktop);
                timings.push(start.elapsed());
                assert_eq!(edit.hovered_window, Some(expected), "{name}");
            }
        }
        timings.sort_unstable();
        eprintln!(
            "synthetic layout: {}/{} hit points; cached update_hover P95 {:?} ({} samples)",
            cases.len(),
            cases.len(),
            timings[timings.len() * 95 / 100 - 1],
            timings.len()
        );
    }

    #[test]
    fn same_cell_boundary_margin_and_single_flight_handoff_at_150_percent() {
        let bounds = rect(-1440, -120, 1440, 900);
        let desktop = ScreenSnapshot::with_windows(
            vec![frame(7, bounds, 144, |_, _| 100)],
            ScreenPoint { x: -1001, y: 400 },
            vec![DetectedWindow::with_id(19, bounds)],
        )
        .unwrap();
        let pos = |x| ScreenPoint { x, y: 400 };
        let inside = pos(-1001);
        let jitter = pos(-995);
        let crossed = pos(-993);
        let key = ProbeKey::at(&desktop, inside).unwrap();
        assert!(ProbeKey::at(&desktop, crossed) == Some(key));
        let sidebar = rect(-1440, -90, 440, 820);
        let document = rect(-1000, -90, 980, 820);
        let mut edit = OverlayEdit::default();
        assert!(edit.probes.begin(key, inside, 144));
        assert!(!edit.probes.begin(key, crossed, 144));
        edit.probes.current(key).unwrap().accessibility = vec![
            region(sidebar, WindowRegionKind::Pane, 3, false),
            region(document, WindowRegionKind::Document, 3, true),
        ];
        edit.probes.current(key).unwrap().retry_at = None;
        edit.probes.running = false;
        for (point, expected) in [(inside, sidebar), (jitter, sidebar), (crossed, document)] {
            edit.hover_pos = Some(point);
            edit.update_hover(&desktop);
            assert_eq!(edit.hovered_window, Some(expected));
        }
        assert!(!edit.probes.begin(key, jitter, 144));
        assert!(edit.probes.begin(key, crossed, 144));
        assert!(
            ProbeCache::default().begin(key, inside, 144),
            "fresh session starts uncached"
        );
    }

    #[test]
    fn empty_probe_retries_only_when_its_retry_deadline_is_reached() {
        let window = DetectedWindow::with_id(1, rect(-1300, 0, 1300, 900));
        let key = ProbeKey {
            window,
            monitor: 1,
            cell: (2, 3),
        };
        let point = ScreenPoint { x: -1200, y: 120 };
        let mut cache = ProbeCache::default();
        assert!(cache.begin(key, point, 96));
        cache.running = false;
        cache.current(key).unwrap().retry_at = Some(Instant::now() + Duration::from_secs(30));
        assert!(!cache.begin(key, point, 96));
        cache.current(key).unwrap().retry_at = Some(Instant::now());
        assert!(cache.begin(key, point, 96));
        assert!(cache.current(key).unwrap().retried);
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    #[ignore = "requires a Windows GPUI event loop; the accessibility provider is mocked"]
    fn staged_hover_reprobes_after_late_same_cell_result_and_empty_retry() {
        use nianova_ext_sdk::{HostScreenCapture, Result};
        use nianova_ui_sdk::{
            ExtensionUiContext, HostWindowActions, WindowAnchorRect, WindowSlotContext,
        };
        use parking_lot::Mutex;
        use std::sync::mpsc::{Receiver, sync_channel};

        struct Actions;
        impl HostWindowActions for Actions {
            fn active_monitor_bounds(&self) -> Option<WindowAnchorRect> {
                None
            }
        }

        struct Backend {
            sidebar: ScreenRect,
            editor: ScreenRect,
            calls: Mutex<Vec<(ScreenPoint, WindowRegionStage)>>,
            release: Mutex<Option<Receiver<()>>>,
        }
        impl HostScreenCapture for Backend {
            fn capture_desktop(&self) -> Result<ScreenSnapshot> {
                panic!("the session already owns its frozen frame");
            }

            fn probe_window_regions(
                &self,
                _: u64,
                _: ScreenRect,
                point: ScreenPoint,
                stage: WindowRegionStage,
            ) -> Result<Vec<WindowRegion>> {
                let matching_calls = {
                    let mut calls = self.calls.lock();
                    calls.push((point, stage));
                    calls.iter().filter(|&&call| call == (point, stage)).count()
                };
                if stage == WindowRegionStage::Native {
                    return Ok(Vec::new());
                }
                if contains(self.sidebar, point) {
                    if let Some(release) = self.release.lock().take() {
                        release.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    return Ok(vec![region(self.sidebar, WindowRegionKind::List, 4, true)]);
                }
                if matching_calls == 1 {
                    return Ok(Vec::new());
                }
                Ok(vec![region(self.editor, WindowRegionKind::Editor, 5, true)])
            }
        }

        let bounds = rect(-1440, -120, 1440, 900);
        let left = ScreenPoint { x: -1001, y: 400 };
        let right = ScreenPoint { x: -993, y: 400 };
        let desktop = Arc::new(
            ScreenSnapshot::with_windows(
                vec![frame(7, bounds, 144, |_, _| 100)],
                left,
                vec![DetectedWindow::with_id(19, bounds)],
            )
            .unwrap(),
        );
        assert!(ProbeKey::at(&desktop, left) == ProbeKey::at(&desktop, right));

        let dir = tempfile::tempdir().unwrap();
        let (release_left, release) = sync_channel(1);
        let backend = Arc::new(Backend {
            sidebar: rect(-1440, -90, 440, 820),
            editor: rect(-1000, -90, 980, 820),
            calls: Mutex::new(Vec::new()),
            release: Mutex::new(Some(release)),
        });
        let (manager, service) = crate::tests::active_capture_with_backend(&dir, backend.clone());
        let runtime = service.runtime().unwrap();
        let owner = CaptureWindows::new(service);
        let storage = manager.ui_storage_for(crate::EXT_CAPTURE_ID).unwrap();
        let ui =
            ExtensionUiContext::new(crate::EXT_CAPTURE_ID, storage, None, None, Arc::new(|_| {}));
        let context = WindowSlotContext::new(ui, Arc::new(Actions), false);
        let session = Arc::new(OverlaySession::new(
            1,
            desktop.clone(),
            runtime.clone(),
            context.clone(),
        ));
        let next_session = Arc::new(OverlaySession::new(2, desktop, runtime, context));

        gpui_kit::application().run(move |cx| {
            gpui_kit::init(cx);
            let hover = |session: &Arc<OverlaySession>,
                         point,
                         owner: &Arc<CaptureWindows>,
                         cx: &mut App| {
                {
                    let mut edit = session.edit.lock();
                    edit.hover_pos = Some(point);
                    edit.update_hover(&session.desktop);
                }
                session.ensure_window_regions_probed(owner, point, cx);
            };
            hover(&session, left, &owner, cx);
            cx.spawn(async move |cx| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while backend.calls.lock().len() < 2 && Instant::now() < deadline {
                    cx.background_executor()
                        .timer(Duration::from_millis(10))
                        .await;
                }
                use WindowRegionStage::{Accessibility, Native};
                assert_eq!(
                    *backend.calls.lock(),
                    [(left, Native), (left, Accessibility)]
                );
                cx.update(|cx| hover(&session, right, &owner, cx));
                assert_eq!(session.edit.lock().hovered_window, Some(bounds));
                release_left.send(()).unwrap();

                let deadline = Instant::now() + Duration::from_secs(5);
                while session.edit.lock().hovered_window != Some(backend.editor)
                    && Instant::now() < deadline
                {
                    cx.background_executor()
                        .timer(Duration::from_millis(10))
                        .await;
                }
                assert_eq!(session.edit.lock().hovered_window, Some(backend.editor));
                assert_eq!(
                    *backend.calls.lock(),
                    [
                        (left, Native),
                        (left, Accessibility),
                        (right, Native),
                        (right, Accessibility),
                        (right, Native),
                        (right, Accessibility),
                    ]
                );
                session.edit.lock().close();
                cx.update(|cx| hover(&next_session, right, &owner, cx));
                assert_eq!(next_session.edit.lock().hovered_window, Some(bounds));
                let deadline = Instant::now() + Duration::from_secs(5);
                while next_session.edit.lock().hovered_window != Some(backend.editor)
                    && Instant::now() < deadline
                {
                    cx.background_executor()
                        .timer(Duration::from_millis(10))
                        .await;
                }
                assert_eq!(
                    next_session.edit.lock().hovered_window,
                    Some(backend.editor)
                );
                assert_eq!(
                    &backend.calls.lock()[6..],
                    [(right, Native), (right, Accessibility)]
                );
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    }

    #[test]
    fn empty_semantic_probe_expands_interior_color_band_to_sidebar_or_window() {
        let window = rect(-1600, -100, 1600, 1000);
        let point = ScreenPoint { x: -750, y: 430 };
        let divider = -1130;
        for (sidebar, expected) in [(true, rect(divider, -100, 1130, 1000)), (false, window)] {
            let pixels = |x, y| {
                if sidebar && x == divider {
                    78
                } else if sidebar && x < divider {
                    43
                } else if (-910..-590).contains(&x) && (-44..844).contains(&y) {
                    65
                } else {
                    30
                }
            };
            let desktop = ScreenSnapshot::with_windows(
                vec![frame(1, window, 120, pixels)],
                point,
                vec![DetectedWindow::with_id(43, window)],
            )
            .unwrap();
            assert_eq!(
                replay_hover(&desktop, point, &[], &[]),
                expected,
                "sidebar divider present: {sidebar}",
            );
        }
    }

    #[test]
    fn visual_workspace_split_requires_continuous_evidence() {
        let bounds = rect(-1600, -100, 1600, 1000);
        let cursor = ScreenPoint { x: -1020, y: 440 };
        let split = -1280;
        let workspace = |x, y| {
            if y < -22 {
                55
            } else if x < split {
                38
            } else {
                83
            }
        };
        let desktop = ScreenSnapshot::new(vec![frame(1, bounds, 96, workspace)], cursor).unwrap();
        let pane = visual_pane(&desktop, bounds, cursor).expect("stable workspace divider");
        assert!(pane.x.abs_diff(split) <= 2, "{pane:?}");
        assert!(pane.y.abs_diff(-22) <= 2, "{pane:?}");
        assert!(contains(pane, cursor));
        let isolated = |x, y| {
            if (425..455).contains(&y) && x < split {
                38
            } else {
                83
            }
        };
        let desktop = ScreenSnapshot::new(vec![frame(1, bounds, 96, isolated)], cursor).unwrap();
        assert_eq!(visual_pane(&desktop, bounds, cursor), None);
    }
}
