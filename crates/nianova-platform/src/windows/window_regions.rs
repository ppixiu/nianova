//! On-demand window region detection in physical desktop coordinates.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use nianova_ext_sdk::capture::RegionScroll;
use nianova_ext_sdk::{
    Result, ScreenPoint, ScreenRect, WindowRegion, WindowRegionKind, WindowRegionStage,
};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationScrollPattern,
    ScrollAmount_NoAmount, ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement,
    TreeScope_Children, UIA_AppBarControlTypeId, UIA_BoundingRectanglePropertyId,
    UIA_CONTROLTYPE_ID, UIA_ControlTypePropertyId, UIA_CustomControlTypeId,
    UIA_DataGridControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_GroupControlTypeId, UIA_IsOffscreenPropertyId, UIA_ListControlTypeId,
    UIA_MenuBarControlTypeId, UIA_PaneControlTypeId, UIA_ScrollPatternId,
    UIA_ScrollVerticallyScrollablePropertyId, UIA_SemanticZoomControlTypeId,
    UIA_StatusBarControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
    UIA_TableControlTypeId, UIA_TextControlTypeId, UIA_TitleBarControlTypeId,
    UIA_ToolBarControlTypeId, UIA_TreeControlTypeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GA_ROOT, GW_CHILD, GW_HWNDNEXT, GetAncestor, GetClassNameW, GetWindow,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
};
use windows::core::{BOOL, Interface};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

use super::capture::{ThreadDpi, visible_window_rect};

const PROBE_BUDGET: Duration = Duration::from_millis(135);
const MAX_DEPTH: usize = 6;
const CONTROL_HOVER_BUDGET: Duration = Duration::from_millis(50);
const COLD_HOVER_RETRY: Duration = Duration::from_millis(20);
const MAX_CONTROL_HOVER_DEPTH: u8 = 24;
const MAX_RAW_HOVER_DEPTH: u8 = 44;
const MAX_CONTROL_HOVER_NODES: usize = 112;
const MAX_RAW_HOVER_NODES: usize = 224;
const MAX_VISITED_NODES: usize = 160;
const MAX_RAW_CANDIDATES: usize = 256;
const MAX_DETECTED_REGIONS: usize = 48;
const MAX_NATIVE_CANDIDATES: usize = 96;
static ACTIVE_PROBES: AtomicUsize = AtomicUsize::new(0);

struct ProbeSlot;

impl ProbeSlot {
    fn acquire() -> Option<Self> {
        ACTIVE_PROBES
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < 2).then_some(count + 1)
            })
            .ok()?;
        Some(Self)
    }
}

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        ACTIVE_PROBES.fetch_sub(1, Ordering::Relaxed);
    }
}

fn right(rect: ScreenRect) -> i64 {
    i64::from(rect.x) + i64::from(rect.width)
}

fn bottom(rect: ScreenRect) -> i64 {
    i64::from(rect.y) + i64::from(rect.height)
}

fn near_rect(a: ScreenRect, b: ScreenRect) -> bool {
    a.x.abs_diff(b.x) <= 4
        && a.y.abs_diff(b.y) <= 4
        && right(a).abs_diff(right(b)) <= 4
        && bottom(a).abs_diff(bottom(b)) <= 4
}

pub(crate) fn normalize_detected_regions(
    window_bounds: ScreenRect,
    raw: Vec<ScreenRect>,
) -> Vec<ScreenRect> {
    let mut regions = Vec::new();
    for rect in raw {
        let x = window_bounds.x.max(rect.x);
        let y = window_bounds.y.max(rect.y);
        let width = right(window_bounds).min(right(rect)) - i64::from(x);
        let height = bottom(window_bounds).min(bottom(rect)) - i64::from(y);
        if width < 24 || height < 24 {
            continue;
        }
        // Each intersection dimension is bounded by the corresponding input dimensions.
        let clipped = ScreenRect {
            x,
            y,
            width: width as u32,
            height: height as u32,
        };
        if clipped.checked_capture_pixels().is_ok()
            && !near_rect(clipped, window_bounds)
            && !regions.iter().any(|&region| near_rect(region, clipped))
        {
            regions.push(clipped);
        }
    }
    regions.sort_by_key(|r| u64::from(r.width) * u64::from(r.height));
    if regions.len() > MAX_DETECTED_REGIONS {
        // Retain both nested targets and the large content panes, even in dense trees.
        let keep_small = MAX_DETECTED_REGIONS / 3;
        let keep_large = MAX_DETECTED_REGIONS - keep_small;
        regions.drain(keep_small..regions.len() - keep_large);
    }
    regions
}

pub(crate) fn detect_window_regions(
    window_id: u64,
    window_bounds: ScreenRect,
) -> Result<Vec<ScreenRect>> {
    if window_id == 0 {
        return Ok(Vec::new());
    }
    window_bounds.checked_capture_pixels()?;
    let Some(slot) = ProbeSlot::acquire() else {
        return Ok(Vec::new());
    };
    let (sender, receiver) = sync_channel(MAX_RAW_CANDIDATES);
    let deadline = Instant::now() + PROBE_BUDGET;
    // A provider can block in a synchronous UIA call. Collect partial results
    // without joining the thread so that the caller's wait stays bounded.
    let _ = thread::Builder::new()
        .name("nianova-uia-probe".into())
        .spawn(move || {
            let _slot = slot;
            let hwnd = HWND(window_id as usize as *mut _);
            probe_window(
                hwnd,
                Candidates {
                    sender,
                    deadline,
                    count: 0,
                },
            );
        });
    let mut raw = Vec::new();
    while raw.len() < MAX_RAW_CANDIDATES {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let Ok(rect) = receiver.recv_timeout(remaining) else {
            break;
        };
        raw.push(rect);
    }
    Ok(normalize_detected_regions(window_bounds, raw))
}

/// The frozen root is authoritative while the overlay covers the live desktop.
pub(crate) fn probe_window_regions(
    window_id: u64,
    window_bounds: ScreenRect,
    point: ScreenPoint,
    stage: WindowRegionStage,
) -> Result<Vec<WindowRegion>> {
    window_bounds.checked_capture_pixels()?;
    let _dpi = ThreadDpi::enter()?;
    let hwnd = HWND(window_id as usize as *mut _);
    let mut pid = 0;
    // SAFETY: This only queries window metadata, and pid is writable.
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let current_root = || {
        let mut current_pid = 0;
        // SAFETY: The handle may disappear during a probe. These queries tolerate that.
        unsafe {
            thread_id != 0
                && GetWindowThreadProcessId(hwnd, Some(&mut current_pid)) == thread_id
                && current_pid == pid
                && GetAncestor(hwnd, GA_ROOT) == hwnd
                && visible_window_rect(hwnd, true)
                    .is_some_and(|rect| clip_to(rect, window_bounds) == Some(window_bounds))
        }
    };
    if !rect_contains(window_bounds, point) || !current_root() {
        return Ok(Vec::new());
    }
    let deadline = Instant::now() + PROBE_BUDGET;
    let mut result = match stage {
        WindowRegionStage::Native => native_branch(hwnd, window_bounds, point, deadline),
        WindowRegionStage::Accessibility if pid == unsafe { GetCurrentProcessId() } => Vec::new(),
        WindowRegionStage::Accessibility => {
            let Some(slot) = ProbeSlot::acquire() else {
                return Ok(Vec::new());
            };
            let (sender, receiver) = sync_channel(MAX_RAW_HOVER_NODES);
            thread::Builder::new()
                .name("nianova-uia-hover".into())
                .spawn(move || {
                    let _slot = slot;
                    let hwnd = HWND(window_id as usize as *mut _);
                    if let Ok(_dpi) = ThreadDpi::enter() {
                        let _ = probe_uia_branch(hwnd, window_bounds, point, deadline, &sender);
                    }
                })
                .map_err(|error| nianova_ext_sdk::NianovaError::Platform(error.to_string()))?;
            let mut candidates = Vec::new();
            while let Ok(region) =
                receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                if !candidates.iter().any(|previous: &WindowRegion| {
                    previous.kind == region.kind
                        && previous.scrollable == region.scrollable
                        && near_rect(previous.bounds, region.bounds)
                }) {
                    candidates.push(region);
                }
            }
            if candidates.len() > MAX_DETECTED_REGIONS {
                candidates.sort_by_key(|region| {
                    (
                        region.kind == WindowRegionKind::Control,
                        region.scrollable != Some(true),
                        matches!(
                            region.kind,
                            WindowRegionKind::Pane | WindowRegionKind::Document
                        ),
                        region_area(region.bounds),
                    )
                });
                candidates.truncate(MAX_DETECTED_REGIONS);
            }
            candidates
        }
    };
    if !current_root() {
        result.clear();
    }
    Ok(result)
}

fn rect_contains(bounds: ScreenRect, point: ScreenPoint) -> bool {
    bounds.x <= point.x
        && bounds.y <= point.y
        && i64::from(point.x) < right(bounds)
        && i64::from(point.y) < bottom(bounds)
}

fn clip_to(native: RECT, parent: ScreenRect) -> Option<ScreenRect> {
    let x = parent.x.max(native.left);
    let y = parent.y.max(native.top);
    let width = right(parent).min(i64::from(native.right)) - i64::from(x);
    let height = bottom(parent).min(i64::from(native.bottom)) - i64::from(y);
    (width > 0 && height > 0).then_some(ScreenRect {
        x,
        y,
        width: width as u32,
        height: height as u32,
    })
}

fn native_branch(
    mut parent: HWND,
    window: ScreenRect,
    point: ScreenPoint,
    deadline: Instant,
) -> Vec<WindowRegion> {
    let mut result = Vec::new();
    let mut parent_bounds = window;
    let mut visited = 0;
    // SAFETY: This walks live child handles without messaging their window procedures.
    unsafe {
        for depth in 1..=MAX_DEPTH as u8 {
            let mut next = GetWindow(parent, GW_CHILD).ok();
            let mut branch = None;
            while let Some(child) = next {
                if visited == MAX_NATIVE_CANDIDATES || Instant::now() >= deadline {
                    return result;
                }
                visited += 1;
                let mut native = RECT::default();
                if IsWindowVisible(child).as_bool()
                    && GetWindowRect(child, &mut native).is_ok()
                    && let Some(bounds) = clip_to(native, parent_bounds)
                    && rect_contains(bounds, point)
                {
                    branch = Some((child, bounds));
                    break;
                }
                next = GetWindow(child, GW_HWNDNEXT).ok();
            }
            let Some((child, bounds)) = branch else {
                break;
            };
            if bounds.width >= 24 && bounds.height >= 24 && !near_rect(bounds, window) {
                result.push(WindowRegion {
                    bounds,
                    kind: native_kind(child),
                    depth,
                    scrollable: None,
                });
            }
            parent = child;
            parent_bounds = bounds;
        }
    }
    result
}

fn native_kind(hwnd: HWND) -> WindowRegionKind {
    let mut name = [0u16; 64];
    // SAFETY: The query writes only into the class name buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut name) };
    let is_class = |class: &str| {
        name[..len as usize]
            .iter()
            .copied()
            .eq(class.encode_utf16())
    };
    if is_class("SysListView32") || is_class("SysTreeView32") || is_class("ListBox") {
        WindowRegionKind::List
    } else if is_class("Edit") || is_class("RICHEDIT50W") {
        WindowRegionKind::Editor
    } else {
        WindowRegionKind::Pane
    }
}

fn probe_uia_branch(
    hwnd: HWND,
    window: ScreenRect,
    point: ScreenPoint,
    deadline: Instant,
    sender: &SyncSender<WindowRegion>,
) -> windows::core::Result<()> {
    let _com = ComMta::enter()?;
    let automation = automation()?;
    // SAFETY: The root HWND was validated by the caller. The query tolerates destruction.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let branch = HoverBranch {
        window,
        point,
        dpi,
        sender,
    };
    let control = branch
        .walk(
            &automation,
            hwnd,
            false,
            deadline.min(Instant::now() + CONTROL_HOVER_BUDGET),
        )
        .unwrap_or_default();
    if !control.specific || control.large_text {
        let raw = branch
            .walk(&automation, hwnd, true, deadline)
            .unwrap_or_default();
        // Some providers populate their tree after the first query. Keep this
        // retry in the same worker, slot and deadline as the initial requests.
        if !control.published
            && !raw.published
            && deadline.saturating_duration_since(Instant::now()) > COLD_HOVER_RETRY * 2
        {
            thread::sleep(COLD_HOVER_RETRY);
            let _ = branch.walk(&automation, hwnd, true, deadline);
        }
    }
    Ok(())
}

#[derive(Default)]
struct HoverEvidence {
    published: bool,
    specific: bool,
    large_text: bool,
}

struct HoverBranch<'a> {
    window: ScreenRect,
    point: ScreenPoint,
    dpi: u32,
    sender: &'a SyncSender<WindowRegion>,
}

impl HoverBranch<'_> {
    fn walk(
        &self,
        automation: &IUIAutomation,
        hwnd: HWND,
        raw: bool,
        deadline: Instant,
    ) -> windows::core::Result<HoverEvidence> {
        let mut evidence = HoverEvidence::default();
        if Instant::now() >= deadline {
            return Ok(evidence);
        }
        let (max_depth, max_nodes) = if raw {
            (MAX_RAW_HOVER_DEPTH, MAX_RAW_HOVER_NODES)
        } else {
            (MAX_CONTROL_HOVER_DEPTH, MAX_CONTROL_HOVER_NODES)
        };
        // SAFETY: All UIA interfaces stay on the initialized worker. Starting
        // from the captured root keeps the screenshot overlay out of the query.
        unsafe {
            let root: IUIAutomationElement = automation.ElementFromHandle(hwnd)?;
            let cache = automation.CreateCacheRequest()?;
            cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
            cache.AddProperty(UIA_ControlTypePropertyId)?;
            cache.AddProperty(UIA_IsOffscreenPropertyId)?;
            cache.AddPattern(UIA_ScrollPatternId)?;
            cache.AddProperty(UIA_ScrollVerticallyScrollablePropertyId)?;
            cache.SetTreeScope(TreeScope_Children)?;
            let condition = if raw {
                automation.RawViewCondition()?
            } else {
                automation.ControlViewCondition()?
            };
            cache.SetTreeFilter(&condition)?;
            let mut pending = vec![(root, self.window, 1)];
            let mut visited = 0;
            while let Some((parent, parent_bounds, depth)) = pending.pop() {
                if visited >= max_nodes || Instant::now() >= deadline {
                    break;
                }
                let Ok(children) = parent
                    .BuildUpdatedCache(&cache)
                    .and_then(|cached| cached.GetCachedChildren())
                else {
                    continue;
                };
                let mut branches = Vec::new();
                let limit = children.Length()?.min((max_nodes - visited) as i32);
                for i in 0..limit {
                    if Instant::now() >= deadline {
                        return Ok(evidence);
                    }
                    visited += 1;
                    let Ok(child) = children.GetElement(i) else {
                        continue;
                    };
                    let Ok(native) = child.CachedBoundingRectangle() else {
                        continue;
                    };
                    // Geometry-free Raw View wrappers can still have visible children.
                    if native.left >= native.right || native.top >= native.bottom {
                        if raw && depth < max_depth {
                            branches.push((child, parent_bounds, depth + 1, true));
                        }
                        continue;
                    }
                    // Ignore virtual text surfaces much larger than the physical root.
                    if native.right.abs_diff(native.left) > self.window.width.saturating_mul(4)
                        || native.bottom.abs_diff(native.top) > self.window.height.saturating_mul(4)
                    {
                        continue;
                    }
                    let Some(bounds) = clip_to(native, parent_bounds).filter(|&bounds| {
                        rect_contains(bounds, self.point)
                            && child
                                .CachedIsOffscreen()
                                .is_ok_and(|value| !value.as_bool())
                    }) else {
                        continue;
                    };
                    let kind = child.CachedControlType().ok();
                    let text_surface =
                        kind == Some(UIA_TextControlTypeId) && self.is_text_surface(bounds);
                    if bounds.width >= 24 && bounds.height >= 24 && !near_rect(bounds, self.window)
                    {
                        let scrollable = child
                            .GetCachedPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                            .and_then(|pattern| pattern.CachedVerticallyScrollable())
                            .ok()
                            .map(|value| value.as_bool());
                        let kind = if text_surface {
                            WindowRegionKind::Editor
                        } else {
                            kind.map_or(WindowRegionKind::Control, region_kind)
                        };
                        let candidate = WindowRegion {
                            bounds,
                            kind,
                            depth,
                            scrollable,
                        };
                        if self.sender.try_send(candidate).is_err() {
                            return Ok(evidence);
                        }
                        evidence.published = true;
                        evidence.large_text |= text_surface;
                        evidence.specific |= self.is_text_surface(bounds)
                            && (matches!(kind, WindowRegionKind::Editor | WindowRegionKind::List)
                                || (kind == WindowRegionKind::Pane
                                    && scrollable == Some(true)
                                    && region_area(bounds) < region_area(self.window) * 3 / 4));
                    }
                    if depth < max_depth
                        && (bounds.width >= 24 && bounds.height >= 24
                            || kind.is_some_and(|kind| {
                                is_container(kind) || kind == UIA_TabItemControlTypeId
                            }))
                    {
                        branches.push((child, bounds, depth + 1, false));
                    }
                }
                // Prefer tight, point-matching geometry. Keep a bounded number of
                // alternatives for overlapping wrappers and siblings without bounds.
                branches.sort_by_key(|(_, bounds, _, blank)| (*blank, region_area(*bounds)));
                pending.extend(
                    branches
                        .into_iter()
                        .take(4)
                        .rev()
                        .map(|(child, bounds, depth, _)| (child, bounds, depth)),
                );
            }
        }
        Ok(evidence)
    }

    fn is_text_surface(&self, bounds: ScreenRect) -> bool {
        let scale = |dp: u64| (dp * u64::from(self.dpi)).div_ceil(96);
        u64::from(bounds.width) >= scale(144)
            && u64::from(bounds.height) >= scale(112)
            && region_area(bounds) >= region_area(self.window).div_ceil(20)
    }
}

fn region_area(bounds: ScreenRect) -> u64 {
    u64::from(bounds.width) * u64::from(bounds.height)
}

#[allow(non_upper_case_globals)]
fn region_kind(kind: UIA_CONTROLTYPE_ID) -> WindowRegionKind {
    match kind {
        UIA_DocumentControlTypeId => WindowRegionKind::Document,
        UIA_EditControlTypeId => WindowRegionKind::Editor,
        UIA_ListControlTypeId
        | UIA_TreeControlTypeId
        | UIA_DataGridControlTypeId
        | UIA_TableControlTypeId => WindowRegionKind::List,
        UIA_PaneControlTypeId
        | UIA_GroupControlTypeId
        | UIA_CustomControlTypeId
        | UIA_TabControlTypeId
        | UIA_WindowControlTypeId => WindowRegionKind::Pane,
        _ => WindowRegionKind::Control,
    }
}

struct Candidates {
    sender: SyncSender<ScreenRect>,
    deadline: Instant,
    count: usize,
}

impl Candidates {
    fn has_budget(&self) -> bool {
        self.count < MAX_RAW_CANDIDATES && Instant::now() < self.deadline
    }

    fn push(&mut self, rect: RECT) -> bool {
        if !self.has_budget() {
            return false;
        }
        if rect.right > rect.left
            && rect.bottom > rect.top
            && rect.right.abs_diff(rect.left) >= 24
            && rect.bottom.abs_diff(rect.top) >= 24
        {
            let rect = ScreenRect {
                x: rect.left,
                y: rect.top,
                width: rect.right.abs_diff(rect.left),
                height: rect.bottom.abs_diff(rect.top),
            };
            if self.sender.try_send(rect).is_err() {
                return false;
            }
            self.count += 1;
        }
        self.has_budget()
    }
}

fn probe_window(hwnd: HWND, mut candidates: Candidates) {
    let Ok(_dpi) = ThreadDpi::enter() else {
        return;
    };
    let mut pid = 0;
    // SAFETY: Window queries tolerate a stale handle. The enumeration callback
    // borrows candidates exclusively and synchronously on this thread.
    unsafe {
        if !candidates.has_budget()
            || !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
        {
            return;
        }
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(collect_child),
            LPARAM((&raw mut candidates) as isize),
        );
        if !candidates.has_budget()
            || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0
            || pid == GetCurrentProcessId()
        {
            // UIA can send WM_GETOBJECT synchronously to providers in our own process.
            return;
        }
    }
    let _ = probe_uia(hwnd, &mut candidates);
}

unsafe extern "system" fn collect_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: EnumChildWindows passes the live Candidates pointer for this call.
    let candidates = unsafe { &mut *(lparam.0 as *mut Candidates) };
    if !candidates.has_budget() || candidates.count >= MAX_NATIVE_CANDIDATES {
        return false.into();
    }
    let mut rect = RECT::default();
    // SAFETY: The child handle comes from EnumChildWindows and rect is writable.
    if unsafe {
        IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && GetWindowRect(hwnd, &mut rect).is_ok()
    } {
        return candidates.push(rect).into();
    }
    true.into()
}

struct ComMta;

impl ComMta {
    fn enter() -> windows::core::Result<Self> {
        // SAFETY: COM is initialized on the dedicated probe thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for ComMta {
    fn drop(&mut self) {
        // SAFETY: This guard balances successful initialization on this thread.
        unsafe { CoUninitialize() };
    }
}

fn automation() -> windows::core::Result<IUIAutomation> {
    // SAFETY: Both callers initialize this thread's COM apartment first.
    unsafe {
        let automation =
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        if let Ok(options) = automation.cast::<IUIAutomation2>() {
            let _ = options.SetConnectionTimeout(60);
            let _ = options.SetTransactionTimeout(60);
        }
        Ok(automation)
    }
}

pub(super) fn try_scroll_uia(
    center: ScreenPoint,
    pid: u32,
    down: bool,
    allow_step: bool,
    is_current: impl Fn() -> bool,
    cursor_in_pane: impl Fn(RECT) -> bool,
    claim_step: impl Fn() -> bool,
) -> Option<RegionScroll> {
    let _com = ComMta::enter().ok()?;
    let deadline = Instant::now() + Duration::from_millis(90);
    // SAFETY: Interfaces stay on this initialized worker thread and input is directed
    // to a scroll provider reached from the selected pane's center.
    unsafe {
        let automation = automation().ok()?;
        let walker = automation.ControlViewWalker().ok()?;
        let mut element = automation
            .ElementFromPoint(POINT {
                x: center.x,
                y: center.y,
            })
            .ok()?;
        for _ in 0..MAX_DEPTH {
            if !is_current() {
                return Some(RegionScroll::OutsideTarget);
            }
            if Instant::now() >= deadline || element.CurrentProcessId().ok()? as u32 != pid {
                return None;
            }
            if let Ok(pattern) =
                element.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                && pattern.CurrentVerticallyScrollable().ok()?.as_bool()
            {
                let pane = element.CurrentBoundingRectangle().ok()?;
                if !cursor_in_pane(pane) {
                    return Some(RegionScroll::OutsideTarget);
                }
                let at_end = down
                    && pattern
                        .CurrentVerticalScrollPercent()
                        .is_ok_and(|value| value >= 100.0);
                if !cursor_in_pane(pane) {
                    return Some(RegionScroll::OutsideTarget);
                }
                if at_end {
                    return Some(RegionScroll::AtEnd);
                }
                if !allow_step {
                    return None;
                }
                let step = if down {
                    ScrollAmount_SmallIncrement
                } else {
                    ScrollAmount_SmallDecrement
                };
                // Once invoked, a provider error can still mean it handled the action.
                // Do not send an additional wheel event on an ambiguous response.
                if !claim_step() {
                    return Some(RegionScroll::OutsideTarget);
                }
                let sent_at = Instant::now();
                return Some(if pattern.Scroll(ScrollAmount_NoAmount, step).is_ok() {
                    RegionScroll::Sent(sent_at)
                } else {
                    RegionScroll::Unavailable
                });
            }
            element = walker.GetParentElement(&element).ok()?;
        }
        None
    }
}

fn probe_uia(hwnd: HWND, candidates: &mut Candidates) -> windows::core::Result<()> {
    let _com = ComMta::enter()?;
    if !candidates.has_budget() {
        return Ok(());
    }
    // SAFETY: COM interfaces are created, used and released in this MTA.
    unsafe {
        let automation = automation()?;
        if !candidates.has_budget() {
            return Ok(());
        }
        let root = automation.ElementFromHandle(hwnd)?;
        if !candidates.has_budget() {
            return Ok(());
        }
        let cache = automation.CreateCacheRequest()?;
        cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
        cache.AddProperty(UIA_ControlTypePropertyId)?;
        cache.AddProperty(UIA_IsOffscreenPropertyId)?;
        cache.SetTreeScope(TreeScope_Children)?;
        cache.SetTreeFilter(&automation.ControlViewCondition()?)?;

        let mut queue = VecDeque::from([(root, 0)]);
        let mut visited = 1; // The root is already resolved.
        while let Some((parent, depth)) = queue.pop_front() {
            if visited >= MAX_VISITED_NODES || !candidates.has_budget() {
                break;
            }
            let cached = parent.BuildUpdatedCache(&cache)?;
            if !candidates.has_budget() {
                break;
            }
            let children = match cached.GetCachedChildren() {
                Ok(children) => children,
                // UIA may return a null array when the cached element has no children.
                Err(err) if err.code().is_ok() => continue,
                Err(err) => return Err(err),
            };
            let remaining = (MAX_VISITED_NODES - visited) as i32;
            for i in 0..children.Length()?.min(remaining) {
                if !candidates.has_budget() {
                    return Ok(());
                }
                let child = children.GetElement(i)?;
                visited += 1;
                let kind = child.CachedControlType()?;
                let container = is_container(kind);
                if (!container && kind != UIA_EditControlTypeId)
                    || child.CachedIsOffscreen()?.as_bool()
                {
                    continue;
                }
                if !candidates.push(child.CachedBoundingRectangle()?) {
                    return Ok(());
                }
                if container && depth + 1 < MAX_DEPTH {
                    queue.push_back((child, depth + 1));
                }
            }
        }
    }
    Ok(())
}

#[allow(non_upper_case_globals)]
fn is_container(kind: UIA_CONTROLTYPE_ID) -> bool {
    matches!(
        kind,
        UIA_PaneControlTypeId
            | UIA_WindowControlTypeId
            | UIA_DocumentControlTypeId
            | UIA_GroupControlTypeId
            | UIA_CustomControlTypeId
            | UIA_TabControlTypeId
            | UIA_ToolBarControlTypeId
            | UIA_ListControlTypeId
            | UIA_TreeControlTypeId
            | UIA_DataGridControlTypeId
            | UIA_TableControlTypeId
            | UIA_MenuBarControlTypeId
            | UIA_StatusBarControlTypeId
            | UIA_TitleBarControlTypeId
            | UIA_AppBarControlTypeId
            | UIA_SemanticZoomControlTypeId
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn vscode_text_surface_geometry_accepts_multiline_columns_but_not_individual_rows() {
        use windows::Win32::UI::Accessibility::UIA_ButtonControlTypeId;

        // 125% DPI, from code-repeat and code-forced-repeat. UIA uses Text
        // for both the merged surface and the two independent surfaces.
        let window = rect(379, 158, 1802, 1127);
        let (sender, _receiver) = sync_channel(1);
        let branch = HoverBranch {
            window,
            point: ScreenPoint { x: 1027, y: 653 },
            dpi: 120,
            sender: &sender,
        };
        for bounds in [
            rect(893, 270, 873, 974),
            rect(821, 270, 429, 974),
            rect(1294, 270, 473, 974),
        ] {
            assert!(branch.is_text_surface(bounds), "{bounds:?}");
        }
        for bounds in [
            rect(505, 668, 562, 26),
            rect(1249, 270, 45, 975),
            rect(821, 270, 179, 974),
            rect(821, 270, 750, 139),
            rect(821, 270, 180, 140),
        ] {
            assert!(!branch.is_text_surface(bounds), "{bounds:?}");
        }
        assert_eq!(
            region_kind(UIA_TextControlTypeId),
            WindowRegionKind::Control
        );
        assert_eq!(region_kind(UIA_PaneControlTypeId), WindowRegionKind::Pane);
        assert_eq!(
            region_kind(UIA_ButtonControlTypeId),
            WindowRegionKind::Control
        );
    }

    #[test]
    fn normalization_clips_then_filters_by_minimum_dimensions() {
        let bounds = rect(-100, -80, 200, 160);
        let raw = vec![
            rect(-110, -90, 34, 34),
            rect(76, 56, 40, 40),
            rect(-123, -20, 23, 24),
            rect(100, 0, 40, 40),
            rect(77, 10, 30, 48),
            rect(0, 57, 48, 30),
            rect(10, 0, 23, 70),
            rect(10, 0, 70, 23),
            rect(10, 0, 0, 70),
        ];
        assert_eq!(
            normalize_detected_regions(bounds, raw),
            [rect(-100, -80, 24, 24), rect(76, 56, 24, 24)],
        );
    }

    #[test]
    fn normalization_excludes_near_duplicates_at_the_four_pixel_boundary() {
        let bounds = rect(0, 0, 200, 160);
        let first = rect(20, 20, 40, 40);
        let outside_tolerance = rect(25, 20, 40, 40);
        let near_full = rect(4, 4, 192, 152);
        let distinct_from_full = rect(4, 4, 191, 152);
        let raw = vec![
            bounds,
            rect(-10, -10, 220, 180),
            near_full,
            first,
            first,
            rect(24, 24, 40, 40),
            outside_tolerance,
            distinct_from_full,
        ];
        assert_eq!(
            normalize_detected_regions(bounds, raw),
            [first, outside_tolerance, distinct_from_full],
        );
    }

    #[test]
    fn normalization_sorts_by_area_stably_for_equal_areas() {
        let larger = rect(5, 10, 70, 50);
        let first_equal = rect(100, 20, 30, 48);
        let second_equal = rect(20, 20, 48, 30);
        let smaller = rect(15, 5, 24, 24);
        assert_eq!(
            normalize_detected_regions(
                rect(0, 0, 240, 160),
                vec![larger, first_equal, second_equal, smaller],
            ),
            [smaller, first_equal, second_equal, larger],
            "equal-area panes must stay in their original order",
        );
    }

    #[test]
    fn normalization_keeps_large_document_and_small_nested_panes_under_cap() {
        let pane = |i: u32| rect(i as i32 * 6, 20, 24 + i, 24);
        let document = rect(10, 12, 575, 96);
        let raw = (0..60).rev().map(pane).chain([document]).collect();
        let kept = normalize_detected_regions(rect(0, 0, 600, 120), raw);
        assert_eq!(kept.len(), MAX_DETECTED_REGIONS);
        assert_eq!(kept.first(), Some(&pane(0)));
        assert!(kept.contains(&pane(59)));
        assert_eq!(kept.last(), Some(&document));
        assert!(
            kept.windows(2)
                .all(|pair| { pair[0].width * pair[0].height <= pair[1].width * pair[1].height })
        );
    }

    #[test]
    fn native_probe_validates_identity_and_bounds() {
        use nianova_ext_sdk::NianovaError;

        assert!(
            detect_window_regions(0, rect(0, 0, 120, 80))
                .unwrap()
                .is_empty()
        );
        for invalid in [rect(0, 0, 0, 80), rect(0, 0, 120, 0)] {
            assert!(matches!(
                detect_window_regions(1, invalid),
                Err(NianovaError::InvalidInput(_))
            ));
        }
    }

    #[test]
    fn native_probe_finds_visible_same_process_child_windows() {
        use crate::capture::{PlatformScreenCapture, ScreenCaptureBackend};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
        };
        use windows::core::w;

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                // The owning thread destroys its own fixture window.
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }

        let _dpi = ThreadDpi::enter().unwrap();
        let create = |parent: Option<HWND>, style: WINDOW_STYLE, x, y, width, height| {
            let ex_style = if parent.is_some() {
                WINDOW_EX_STYLE::default()
            } else {
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW
            };
            // STATIC is a system class, and the parent handle belongs to this test.
            TestWindow(
                unsafe {
                    CreateWindowExW(
                        ex_style,
                        w!("STATIC"),
                        w!(""),
                        style,
                        x,
                        y,
                        width,
                        height,
                        parent,
                        None,
                        None,
                        None,
                    )
                }
                .unwrap(),
            )
        };
        let parent = create(None, WS_POPUP | WS_VISIBLE, 24, 24, 160, 120);
        let child = create(Some(parent.0), WS_CHILD | WS_VISIBLE, 12, 16, 64, 48);
        let _hidden = create(Some(parent.0), WS_CHILD, 90, 20, 40, 40);
        let bounds = |window: &TestWindow| {
            let mut native = RECT::default();
            // The fixture keeps the window alive and native is writable.
            unsafe { GetWindowRect(window.0, &mut native) }.unwrap();
            rect(
                native.left,
                native.top,
                native.right.abs_diff(native.left),
                native.bottom.abs_diff(native.top),
            )
        };
        let window_id = parent.0.0 as usize as u64;
        let root = bounds(&parent);
        let child_bounds = bounds(&child);
        let point = ScreenPoint {
            x: child_bounds.x + 16,
            y: child_bounds.y + 12,
        };
        assert_eq!(
            PlatformScreenCapture
                .detect_window_regions(window_id, root)
                .unwrap(),
            [child_bounds],
        );
        let regions =
            probe_window_regions(window_id, root, point, WindowRegionStage::Native).unwrap();
        assert!(
            regions
                .iter()
                .any(|region| region.bounds == child_bounds && region.depth > 0)
        );
        assert!(
            probe_window_regions(window_id, root, point, WindowRegionStage::Accessibility)
                .unwrap()
                .is_empty(),
            "UIA should not query the same-process fixture"
        );
        let outside = ScreenPoint {
            x: root.x + root.width as i32,
            y: point.y,
        };
        for stage in [WindowRegionStage::Native, WindowRegionStage::Accessibility] {
            assert!(
                probe_window_regions(window_id, root, outside, stage)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                probe_window_regions(child.0.0 as usize as u64, child_bounds, point, stage)
                    .unwrap()
                    .is_empty(),
                "a child HWND is not the frozen root"
            );
        }
    }
}
