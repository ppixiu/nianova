//! Independent, movable desktop pins rendered from the same sRGB data as exports.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, DismissEvent, Entity, FocusHandle,
    Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseUpEvent,
    ObjectFit, ParentElement as _, Pixels, Point, Render, Role, ScrollDelta, ScrollEvent, Size,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription, Task, WeakEntity,
    Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowKind, WindowOptions,
    div, img, open_window, point, px, size,
};
use nianova_ext_sdk::{ClipboardPayload, NianovaError, Result, ScreenMonitor, ScreenRect};
use nianova_ui_sdk::design::design_tokens;
use nianova_ui_sdk::{
    HostWindowActions, WindowCornerPreference, WindowSlotContext,
    is_hiding_windows_for_desktop_capture, prompt_save_png,
};

use crate::overlay::{PlacedImage, display_images};
use crate::ui::{CaptureWindows, dpi_scale};
use crate::{CaptureImage, CaptureRuntime};

const PIN_MAX_WORK_AREA_RATIO: f32 = 0.85;
const PIN_MIN_EDGE: f32 = 24.0;
const PIN_OFFSET: f32 = 12.0;
const PIN_WHEEL_ZOOM_FACTOR: f32 = 1.12;
const PIN_TOAST_DURATION: Duration = Duration::from_millis(1600);
const PIN_MENU_BLUR_GRACE: Duration = Duration::from_millis(150);

pub(crate) struct PinAnchor {
    pub selection: ScreenRect,
    pub monitor: ScreenMonitor,
}

pub(crate) struct PreparedPin {
    image: CaptureImage,
    tiles: Vec<PlacedImage>,
}

impl PreparedPin {
    /// Called from the background executor before allocating a view or opening a window.
    pub fn new(image: CaptureImage) -> Result<Self> {
        let bounds = ScreenRect {
            x: 0,
            y: 0,
            width: image.width,
            height: image.height,
        };
        bounds.checked_capture_pixels()?;
        let pixels = image::load_from_memory_with_format(&image.png_bytes, image::ImageFormat::Png)
            .map_err(|err| NianovaError::InvalidInput(format!("无法解码贴图：{err}")))?
            .into_rgba8();
        if pixels.dimensions() != (image.width, image.height) {
            return Err(NianovaError::InvalidInput(
                "贴图尺寸与图像数据不一致".into(),
            ));
        }
        let tiles = display_images(bounds, pixels.as_raw())?;
        Ok(Self { image, tiles })
    }
}

pub(crate) fn open_pin(
    pin: PreparedPin,
    anchor: Option<PinAnchor>,
    ctx: &WindowSlotContext,
    owner: Arc<CaptureWindows>,
    runtime: Arc<CaptureRuntime>,
    request: u64,
    cx: &mut App,
) -> Task<Result<AnyWindowHandle>> {
    let preferred = anchor.as_ref().and_then(|anchor| {
        let id = ctx.window_actions.capture_display_id(anchor.monitor, cx)?;
        cx.displays().into_iter().find(|display| display.id() == id)
    });
    let active = cx.active_window().and_then(|handle| {
        handle
            .update(cx, |_, window, cx| window.display(cx))
            .ok()
            .flatten()
    });
    let Some(display) = preferred.or(active).or_else(|| cx.primary_display()) else {
        return Task::ready(Err(NianovaError::Platform("找不到贴图所在的显示器".into())));
    };
    let work_area = display.visible_bounds();
    let display_origin = display.bounds().origin;
    let initial_scale = anchor
        .as_ref()
        .map_or(1.0, |anchor| dpi_scale(anchor.monitor).max(0.5));
    let origin = anchor.and_then(|anchor| {
        (ctx.window_actions.capture_display_id(anchor.monitor, cx) == Some(display.id())).then(
            || {
                let scale = dpi_scale(anchor.monitor);
                let rel_x = (i64::from(anchor.selection.x) - i64::from(anchor.monitor.bounds.x))
                    as f32
                    / scale;
                let rel_y = (i64::from(anchor.selection.y) - i64::from(anchor.monitor.bounds.y))
                    as f32
                    / scale;
                point(
                    display_origin.x + px(rel_x + PIN_OFFSET),
                    display_origin.y + px(rel_y + PIN_OFFSET),
                )
            },
        )
    });
    let bounds = pin_bounds(&pin.image, work_area, origin, initial_scale);
    let window_actions = Arc::clone(&ctx.window_actions);
    let opened = open_window(
        WindowOptions {
            kind: WindowKind::PopUp,
            titlebar: None,
            show: true,
            focus: false,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            display_id: Some(display.id()),
            is_movable: true,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Opaque,
            ..Default::default()
        },
        cx,
        move |window, cx| {
            window_actions.apply_window_corner_preference(
                window,
                WindowCornerPreference::DoNotRound,
                cx,
            );
            cx.new(|cx| {
                PinView::new(
                    pin,
                    initial_scale,
                    owner,
                    runtime,
                    request,
                    window_actions,
                    window,
                    cx,
                )
            })
        },
    );
    cx.spawn(async move |_| {
        opened
            .await
            .map(|(handle, _)| handle)
            .map_err(|err| NianovaError::Platform(format!("无法打开置顶贴图：{err}")))
    })
}

fn pin_bounds(
    image: &CaptureImage,
    work_area: Bounds<Pixels>,
    origin: Option<Point<Pixels>>,
    initial_scale: f32,
) -> Bounds<Pixels> {
    let aspect = image.width as f32 / image.height as f32;
    let natural_width = (image.width as f32 / initial_scale.max(0.5)).max(PIN_MIN_EDGE);
    let max_limit = size(
        px((work_area.size.width.as_f32() * PIN_MAX_WORK_AREA_RATIO).max(PIN_MIN_EDGE)),
        px((work_area.size.height.as_f32() * PIN_MAX_WORK_AREA_RATIO).max(PIN_MIN_EDGE)),
    );
    let extent = fitted_size(aspect, natural_width, max_limit);
    let origin = origin
        .unwrap_or_else(|| work_area.center() - point(extent.width / 2.0, extent.height / 2.0));
    let x = origin
        .x
        .max(work_area.left())
        .min((work_area.right() - extent.width).max(work_area.left()));
    let y = origin
        .y
        .max(work_area.top())
        .min((work_area.bottom() - extent.height).max(work_area.top()));
    Bounds::new(point(x, y), extent)
}

fn fitted_size(aspect: f32, width: f32, limit: Size<Pixels>) -> Size<Pixels> {
    let width = width
        .max(1.0)
        .min(limit.width.as_f32().max(1.0))
        .min((limit.height.as_f32() * aspect).max(1.0));
    size(px(width), px((width / aspect).max(1.0)))
}

pub(crate) struct PinView {
    id: u64,
    pin: PreparedPin,
    initial_scale: f32,
    owner: Arc<CaptureWindows>,
    runtime: Arc<CaptureRuntime>,
    window_actions: Arc<dyn HostWindowActions>,
    focus: FocusHandle,
    copying: bool,
    saving: bool,
    feedback: Option<&'static str>,
    feedback_seq: u64,
}

impl PinView {
    // gpui view constructors take view params plus window/cx context.
    #[allow(clippy::too_many_arguments)]
    fn new(
        pin: PreparedPin,
        initial_scale: f32,
        owner: Arc<CaptureWindows>,
        runtime: Arc<CaptureRuntime>,
        request: u64,
        window_actions: Arc<dyn HostWindowActions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Nianova 贴图");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let release_owner = Arc::clone(&owner);
        cx.on_release(move |view, cx| {
            release_owner.close_pin_menu_for(request, cx);
            release_owner.forget_pin(request);
            for tile in &view.pin.tiles {
                cx.drop_image(Arc::clone(&tile.image), None);
            }
        })
        .detach();
        Self {
            id: request,
            pin,
            initial_scale: initial_scale.max(0.5),
            owner,
            runtime,
            window_actions,
            focus,
            copying: false,
            saving: false,
            feedback: None,
            feedback_seq: 0,
        }
    }

    fn menu_target(&self, window: &Window, cx: &Context<Self>) -> PinMenuTarget {
        PinMenuTarget {
            pin_window_handle: window.window_handle(),
            weak_pin: cx.entity().downgrade(),
            pin_focus: self.focus.clone(),
            copying: self.copying,
            saving: self.saving,
        }
    }

    fn show_feedback(&mut self, message: &'static str, cx: &mut Context<Self>) {
        self.feedback_seq += 1;
        let seq = self.feedback_seq;
        self.feedback = Some(message);
        cx.notify();
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(PIN_TOAST_DURATION).await;
            let _ = view.update(cx, |this, cx| {
                if this.feedback_seq == seq {
                    this.feedback = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if self.copying {
            return;
        }
        self.copying = true;
        let runtime = Arc::clone(&self.runtime);
        let image = self.pin.image.clone();
        let task = cx.background_executor().spawn(async move {
            runtime
                .clipboard
                .write_payload(&ClipboardPayload::ImagePng {
                    png_bytes: image.png_bytes.as_ref().to_vec(),
                    width: image.width,
                    height: image.height,
                })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |this, cx| {
                this.copying = false;
                this.show_feedback(
                    if result.is_ok() {
                        "已复制"
                    } else {
                        "复制失败"
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.saving = true;
        let exporter = Arc::clone(&self.runtime.file_exporter);
        let png = Arc::clone(&self.pin.image.png_bytes);
        let task = prompt_save_png(exporter, png, cx);
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |this, cx| {
                this.saving = false;
                match result {
                    Ok(true) => this.show_feedback("已保存", cx),
                    Ok(false) => {}
                    Err(_) => this.show_feedback("保存失败", cx),
                }
            });
        })
        .detach();
    }

    fn resize(&self, factor: f32, window: &mut Window, cx: &Context<Self>) {
        let aspect = self.pin.image.width as f32 / self.pin.image.height as f32;
        let width = (window.viewport_size().width.as_f32() * factor)
            .max(PIN_MIN_EDGE.max(PIN_MIN_EDGE * aspect));
        let limit = window
            .display(cx)
            .map_or(size(px(1920.0), px(1080.0)), |display| {
                display.visible_bounds().size
            });
        window.resize(fitted_size(aspect, width, limit));
    }

    fn reset_size(&self, window: &mut Window, cx: &Context<Self>) {
        let aspect = self.pin.image.width as f32 / self.pin.image.height as f32;
        let width = (self.pin.image.width as f32 / self.initial_scale)
            .max(PIN_MIN_EDGE.max(PIN_MIN_EDGE * aspect));
        let limit = window
            .display(cx)
            .map_or(size(px(1920.0), px(1080.0)), |display| {
                display.visible_bounds().size
            });
        window.resize(fitted_size(aspect, width, limit));
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.owner.close_pin_menu_for(self.id, cx);
        let dy = match event.delta {
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => delta.y.as_f32(),
        };
        if dy > 0.0 {
            self.resize(PIN_WHEEL_ZOOM_FACTOR, window, cx);
        } else if dy < 0.0 {
            self.resize(1.0 / PIN_WHEEL_ZOOM_FACTOR, window, cx);
        }
        cx.stop_propagation();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.owner.close_pin_menu_for(self.id, cx);
        match event.keystroke.key.as_str() {
            "escape" => window.remove_window(),
            "c" if event.keystroke.modifiers.control => self.copy(cx),
            "s" if event.keystroke.modifiers.control => self.save(cx),
            "+" | "=" => self.resize(1.25, window, cx),
            "-" => self.resize(0.8, window, cx),
            "0" => self.reset_size(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for PinView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let id = self.id;
        let viewport = window.viewport_size();
        let image = &self.pin.image;
        let (sx, sy) = (
            viewport.width.as_f32() / image.width as f32,
            viewport.height.as_f32() / image.height as f32,
        );
        let fill = cx.theme().background;
        let border = cx.theme().border;
        let fg = cx.theme().foreground;
        let radius = design_tokens(cx).chip_radius;
        let tiles = self.pin.tiles.iter().enumerate().map(|(i, tile)| {
            let rect = tile.bounds;
            img(Arc::clone(&tile.image))
                .id(("pin-image", i))
                .absolute()
                .left(px(rect.x as f32 * sx))
                .top(px(rect.y as f32 * sy))
                .w(px(rect.width as f32 * sx))
                .h(px(rect.height as f32 * sy))
                .object_fit(ObjectFit::Fill)
                .with_fallback(|| div().child("贴图无法显示").into_any_element())
        });
        div()
            .id(("desktop-pin", id))
            .role(Role::Group)
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(fill)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_scroll(cx.listener(Self::scroll_wheel))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.owner.close_pin_menu_for(this.id, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| {
                    this.owner.close_pin_menu_for(this.id, cx);
                    cx.stop_propagation();
                    this.focus.focus(window, cx);
                }),
            )
            // Consume right mouse-up over the caption drag region so Windows never opens its
            // native system titlebar menu, and show a standalone gpui-kit popup menu window that
            // can extend outside the pin window bounds.
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    cx.stop_propagation();
                    let pin_id = this.id;
                    let target = this.menu_target(window, cx);
                    let window_actions = Arc::clone(&this.window_actions);
                    this.owner.open_pin_menu(
                        pin_id,
                        target,
                        window_actions,
                        event.position,
                        window,
                        cx,
                    );
                }),
            )
            .child(
                div()
                    .id("pin-drag")
                    .absolute()
                    .inset_0()
                    .window_control_area(WindowControlArea::Drag)
                    .children(tiles),
            )
            .when_some(self.feedback, |view, message| {
                view.child(
                    div()
                        .id("pin-feedback")
                        .absolute()
                        .left(px(8.0))
                        .bottom(px(8.0))
                        .px_2p5()
                        .py_1()
                        .rounded(px(radius))
                        .bg(fill.opacity(0.92))
                        .border_1()
                        .border_color(border)
                        .text_xs()
                        .text_color(fg)
                        .child(message),
                )
            })
            .occlude()
    }
}

/// Pre-captured target of a pin context menu so item callbacks always act on the
/// pin window and `PinView`, never on the transient menu window.
pub(crate) struct PinMenuTarget {
    pin_window_handle: AnyWindowHandle,
    weak_pin: WeakEntity<PinView>,
    pin_focus: FocusHandle,
    copying: bool,
    saving: bool,
}

pub(crate) fn pin_menu_size_dp(rem_px: f32) -> (f32, f32) {
    let rem = rem_px.clamp(10.0, 32.0);
    let width = (11.5 * rem).max(168.0).ceil();
    let height = (13.375 * rem + 6.0).ceil();
    (width, height)
}

pub(crate) fn fallback_pin_menu_bounds(
    pin_bounds: Bounds<Pixels>,
    event_position: Point<Pixels>,
    width_dp: f32,
    height_dp: f32,
    work_area: Bounds<Pixels>,
) -> Bounds<Pixels> {
    let origin = pin_bounds.origin + event_position + point(px(4.0), px(4.0));
    let menu_size = size(px(width_dp), px(height_dp));
    let max_x = (work_area.right() - menu_size.width).max(work_area.left());
    let max_y = (work_area.bottom() - menu_size.height).max(work_area.top());
    let x = origin.x.clamp(work_area.left(), max_x);
    let y = origin.y.clamp(work_area.top(), max_y);
    Bounds::new(point(x, y), menu_size)
}

fn pin_action_item(
    label: &str,
    target: &PinMenuTarget,
    action: impl Fn(&mut PinView, &mut Window, &mut Context<PinView>) + 'static,
) -> PopupMenuItem {
    let pin_window_handle = target.pin_window_handle;
    let weak_pin = target.weak_pin.clone();
    let pin_focus = target.pin_focus.clone();
    PopupMenuItem::new(label).on_click(move |_, _, cx| {
        let _ = pin_window_handle.update(cx, |_, pin_win, cx| {
            pin_focus.focus(pin_win, cx);
            let _ = weak_pin.update(cx, |pin, cx| action(pin, pin_win, cx));
        });
    })
}

pub(crate) struct PinMenuView {
    menu: Entity<PopupMenu>,
    rounded_corners: bool,
    was_active: bool,
    opened_at: Instant,
    closing: bool,
    _subscriptions: Vec<Subscription>,
}

impl PinMenuView {
    pub(crate) fn new(
        target: PinMenuTarget,
        width_dp: f32,
        rounded_corners: bool,
        generation: u64,
        owner: Arc<CaptureWindows>,
        menu_window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        menu_window.set_window_title("Nianova 贴图菜单");
        let menu = PopupMenu::build(menu_window, cx, move |menu, _, _| {
            let copy_item = pin_action_item("复制图片", &target, |pin, _, cx| pin.copy(cx))
                .disabled(target.copying);
            let save_item = pin_action_item("另存为 PNG…", &target, |pin, _, cx| pin.save(cx))
                .disabled(target.saving);
            let ocr_handle = target.pin_window_handle;
            let ocr_pin = target.weak_pin.clone();
            let ocr_item = PopupMenuItem::new("识别文字 (OCR)").on_click(move |_, _, cx| {
                let _ = ocr_handle.update(cx, |_, pin_win, cx| {
                    let _ = ocr_pin.update(cx, |pin, cx| {
                        pin.owner.ocr_pin_image(pin.pin.image.clone(), pin_win, cx);
                    });
                });
            });
            let zoom_in_item = pin_action_item("放大", &target, |pin, pin_win, cx| {
                pin.resize(1.25, pin_win, cx);
            });
            let zoom_out_item = pin_action_item("缩小", &target, |pin, pin_win, cx| {
                pin.resize(0.8, pin_win, cx);
            });
            let reset_item = pin_action_item("实际大小 (100%)", &target, |pin, pin_win, cx| {
                pin.reset_size(pin_win, cx);
            });
            let close_handle = target.pin_window_handle;
            let close_item = PopupMenuItem::new("关闭贴图")
                .danger()
                .on_click(move |_, _, cx| {
                    let _ = close_handle.update(cx, |_, pin_win, _| pin_win.remove_window());
                });
            menu.min_w(px(width_dp - 2.0))
                .max_w(px(width_dp - 2.0))
                .scrollable(false)
                .item(copy_item)
                .item(save_item)
                .item(ocr_item)
                .separator()
                .item(zoom_in_item)
                .item(zoom_out_item)
                .item(reset_item)
                .separator()
                .item(close_item)
        });

        let menu_focus = menu.focus_handle(cx);
        menu_focus.focus(menu_window, cx);
        menu_window.on_next_frame(move |menu_window, cx| {
            menu_focus.focus(menu_window, cx);
        });

        let dismiss_sub =
            cx.subscribe_in(&menu, menu_window, |this, _, _: &DismissEvent, win, _| {
                this.closing = true;
                win.remove_window();
            });
        let activation_sub = cx.observe_window_activation(menu_window, |this, win, cx| {
            if win.is_window_active() {
                this.was_active = true;
            }
            if !win.is_window_active()
                && !is_hiding_windows_for_desktop_capture(cx)
                && (this.was_active || this.opened_at.elapsed() >= PIN_MENU_BLUR_GRACE)
                && !this.closing
            {
                this.closing = true;
                win.remove_window();
            }
        });

        let menu_handle = menu_window.window_handle();
        let release_owner = owner;
        cx.on_release(move |_, _| {
            release_owner.clear_pin_menu_handle(generation, menu_handle);
        })
        .detach();

        Self {
            menu,
            rounded_corners,
            was_active: menu_window.is_window_active(),
            opened_at: Instant::now(),
            closing: false,
            _subscriptions: vec![dismiss_sub, activation_sub],
        }
    }
}

impl Render for PinMenuView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let popover = cx.theme().popover;
        let border = cx.theme().border;
        div()
            .id("pin-context-menu-root")
            .size_full()
            .bg(popover)
            .when(!self.rounded_corners, |el| {
                el.rounded(px(design_tokens(cx).window_radius))
            })
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key.as_str() == "escape" {
                    cx.stop_propagation();
                    this.closing = true;
                    window.remove_window();
                }
            }))
            .child(self.menu.clone())
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Bounds, point, px, size};

    use super::{fallback_pin_menu_bounds, pin_menu_size_dp};

    fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<gpui_kit::Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    #[test]
    fn pin_menu_size_scales_with_rem_without_clipping_or_scrollbars() {
        let (w16, h16) = pin_menu_size_dp(16.0);
        assert_eq!(w16, 184.0);
        assert_eq!(h16, 220.0);

        // 7 items (1.625*rem each) + 2 separators (0.25*rem + 2px) + 8 gaps (0.125*rem)
        // + p_1 vertical padding (0.5*rem) + 2px window border.
        for rem in [10.0_f32, 12.0, 14.0, 16.0, 20.0, 24.0, 32.0] {
            let (w, h) = pin_menu_size_dp(rem);
            let expected_h = (13.375 * rem + 6.0).ceil();
            let expected_w = (11.5 * rem).max(168.0).ceil();
            assert!((h - expected_h).abs() < 1e-4, "rem={rem}: height {h}");
            assert!((w - expected_w).abs() < 1e-4, "rem={rem}: width {w}");
            assert!(w >= 168.0 && h > 0.0);
        }

        // Font size clamped to [10, 32] matches the theme font_size clamp.
        assert_eq!(pin_menu_size_dp(2.0), pin_menu_size_dp(10.0));
        assert_eq!(pin_menu_size_dp(96.0), pin_menu_size_dp(32.0));
    }

    #[test]
    fn fallback_menu_bounds_not_clipped_by_tiny_pin_and_stay_in_work_area() {
        let work = bounds(0.0, 0.0, 1920.0, 1040.0);
        let (w, h) = pin_menu_size_dp(16.0);
        // A 24x24 pin near the middle of the screen: menu is anchored to the cursor offset
        // and must keep its full menu size rather than being clamped to 24x24.
        let pin = bounds(800.0, 400.0, 24.0, 24.0);
        let menu = fallback_pin_menu_bounds(pin, point(px(12.0), px(12.0)), w, h, work);
        assert_eq!(menu.size.width, px(w));
        assert_eq!(menu.size.height, px(h));
        assert_eq!(menu.origin.x, px(800.0 + 12.0 + 4.0));
        assert_eq!(menu.origin.y, px(400.0 + 12.0 + 4.0));
        assert!(menu.right() > pin.right() && menu.bottom() > pin.bottom());

        // Near bottom-right corner the menu flips back inside screen work_area, never pin bounds.
        let corner_pin = bounds(1890.0, 1012.0, 24.0, 24.0);
        let clamped = fallback_pin_menu_bounds(corner_pin, point(px(20.0), px(20.0)), w, h, work);
        assert_eq!(clamped.size.width, px(w));
        assert_eq!(clamped.size.height, px(h));
        assert_eq!(clamped.right(), px(1920.0));
        assert_eq!(clamped.bottom(), px(1040.0));

        // Secondary monitor with negative origin and non-zero top offset.
        let left_work = bounds(-2560.0, -40.0, 2560.0, 1440.0);
        let offscreen_pin = bounds(-3000.0, -100.0, 24.0, 24.0);
        let clamped_left =
            fallback_pin_menu_bounds(offscreen_pin, point(px(0.0), px(0.0)), w, h, left_work);
        assert_eq!(clamped_left.left(), px(-2560.0));
        assert_eq!(clamped_left.top(), px(-40.0));
        assert_eq!(clamped_left.size.width, px(w));
        assert_eq!(clamped_left.size.height, px(h));
    }
}
