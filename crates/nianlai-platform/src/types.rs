//! Framework-agnostic geometry and platform event value types.

/// Axis-aligned rectangle in physical display pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PhysRect {
    /// Linearly interpolates between `self` and `to` using factor `t`.
    pub fn lerp(self, to: Self, t: f32) -> Self {
        let mix = |a: i32, b: i32| -> i32 { (a as f32 + (b - a) as f32 * t).round() as i32 };
        Self {
            x: mix(self.x, to.x),
            y: mix(self.y, to.y),
            w: mix(self.w, to.w),
            h: mix(self.h, to.h),
        }
    }
}

/// Axis-aligned rectangle in DPI-scaled logical units (framework-agnostic).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogicalRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

fn effective_dpi(dpi: u32) -> f32 {
    if dpi == 0 { 96.0 } else { dpi as f32 }
}

/// Converts a physical pixel rectangle to logical coordinates for the given DPI.
pub fn phys_to_logical(rect: PhysRect, dpi: u32) -> LogicalRect {
    let scale = effective_dpi(dpi) / 96.0;
    LogicalRect {
        x: rect.x as f32 / scale,
        y: rect.y as f32 / scale,
        w: rect.w as f32 / scale,
        h: rect.h as f32 / scale,
    }
}

/// Converts density-independent pixels (`dp`) to physical pixels at `dpi`.
pub fn dp_to_px(dp: f32, dpi: u32) -> i32 {
    (dp * (effective_dpi(dpi) / 96.0)).round() as i32
}

/// Computes the `(quick, full)` search window bounds inside `work` for `dpi`.
pub fn compute_search_rects(work: PhysRect, dpi: u32) -> (PhysRect, PhysRect) {
    let qw = dp_to_px(680.0, dpi).min((work.w - 32).max(1));
    let qh = dp_to_px(420.0, dpi).min((work.h - 32).max(1));
    let qx = work.x + (work.w - qw) / 2;
    let qy = work.y + (work.h - qh) / 2;
    let qy_min = work.y + 16;
    let qy_max = (work.y + work.h - qh - 16).max(qy_min);
    let quick = PhysRect {
        x: qx,
        y: qy.clamp(qy_min, qy_max),
        w: qw,
        h: qh,
    };

    let fw = dp_to_px(1120.0, dpi).min((work.w - 48).max(1));
    let fh = dp_to_px(680.0, dpi).min((work.h - 48).max(1));
    let fx = work.x + (work.w - fw) / 2;
    let fy = work.y + (work.h - fh) / 2;
    let fy_min = work.y + 16;
    let fy_max = (work.y + work.h - fh - 16).max(fy_min);
    let full = PhysRect {
        x: fx,
        y: fy.clamp(fy_min, fy_max),
        w: fw,
        h: fh,
    };

    (quick, full)
}

/// Computes a clamped tray popover rectangle anchored near `icon_rect` inside `work`.
///
/// Falls back to the bottom-right corner of `work` when `icon_rect` is unavailable or empty.
pub fn compute_tray_popover_rect(
    icon_rect: Option<PhysRect>,
    work: PhysRect,
    dpi: u32,
    width_dp: f32,
    height_dp: f32,
) -> PhysRect {
    let w = dp_to_px(width_dp, dpi).min((work.w - 16).max(1));
    let h = dp_to_px(height_dp, dpi).min((work.h - 16).max(1));
    let margin = dp_to_px(8.0, dpi);

    let (raw_x, raw_y) = if let Some(icon) = icon_rect.filter(|r| r.w > 0 && r.h > 0) {
        let center_x = icon.x + icon.w / 2;
        let x = center_x - w / 2;
        let y = if icon.y >= work.y + work.h / 2 {
            icon.y - h - margin
        } else {
            icon.y + icon.h + margin
        };
        (x, y)
    } else {
        (work.x + work.w - w - margin, work.y + work.h - h - margin)
    };

    let min_x = work.x + margin;
    let max_x = (work.x + work.w - w - margin).max(min_x);
    let min_y = work.y + margin;
    let max_y = (work.y + work.h - h - margin).max(min_y);

    PhysRect {
        x: raw_x.clamp(min_x, max_x),
        y: raw_y.clamp(min_y, max_y),
        w,
        h,
    }
}

/// Computes a popup rectangle anchored near `cursor` (like a context menu) inside `work`,
/// flipping to the opposite side or clamping against work-area edges so it stays fully visible.
///
/// Falls back to centering inside `work` when `cursor` is unavailable.
pub fn compute_cursor_popup_rect(
    cursor: Option<(i32, i32)>,
    work: PhysRect,
    dpi: u32,
    width_dp: f32,
    height_dp: f32,
) -> PhysRect {
    let margin = dp_to_px(12.0, dpi);
    let offset = dp_to_px(8.0, dpi);
    let max_w = (work.w - margin * 2).max(1);
    let max_h = (work.h - margin * 2).max(1);
    let w = dp_to_px(width_dp, dpi).min(max_w);
    let h = dp_to_px(height_dp, dpi).min(max_h);

    let min_x = work.x + margin;
    let max_x = (work.x + work.w - w - margin).max(min_x);
    let min_y = work.y + margin;
    let max_y = (work.y + work.h - h - margin).max(min_y);

    let (raw_x, raw_y) = if let Some((cx, cy)) = cursor {
        let right_x = cx.saturating_add(offset);
        let x = if right_x <= max_x {
            right_x
        } else {
            cx.saturating_sub(w).saturating_sub(offset)
        };
        let below_y = cy.saturating_add(offset);
        let y = if below_y <= max_y {
            below_y
        } else {
            cy.saturating_sub(h).saturating_sub(offset)
        };
        (x, y)
    } else {
        (work.x + (work.w - w) / 2, work.y + (work.h - h) / 2)
    };

    PhysRect {
        x: raw_x.clamp(min_x, max_x),
        y: raw_y.clamp(min_y, max_y),
        w,
        h,
    }
}

/// Mouse button associated with a tray icon click event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayMouseButton {
    Left,
    Right,
    Middle,
}

/// Normalized event emitted by the system tray backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Click {
        rect: Option<PhysRect>,
        button: TrayMouseButton,
    },
}

/// Normalized event emitted when a registered global hotkey fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotkeyEvent {
    pub id: u32,
    pub pressed: bool,
}
