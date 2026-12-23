//! Independent, movable desktop pins rendered from the same sRGB data as exports.

use std::sync::Arc;

use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, FocusHandle, InteractiveElement as _,
    IntoElement, KeyDownEvent, ObjectFit, ParentElement as _, Pixels, Point, Render, Role, Size,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Task, Window,
    WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowKind, WindowOptions, div,
    img, open_window, point, px, size,
};
use nianlai_ext_sdk::{ClipboardPayload, NianlaiError, Result, ScreenMonitor, ScreenRect};
use nianlai_ui_sdk::WindowSlotContext;
use nianlai_ui_sdk::design::{design_tokens, ghost_button};

use crate::overlay::{PlacedImage, display_images};
use crate::ui::{CaptureWindows, dpi_scale};
use crate::{CaptureImage, CaptureRuntime};

const PIN_INITIAL_EDGE: f32 = 560.0;
const PIN_MIN_EDGE: f32 = 24.0;
const PIN_OFFSET: f32 = 12.0;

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
            .map_err(|err| NianlaiError::InvalidInput(format!("无法解码贴图：{err}")))?
            .into_rgba8();
        if pixels.dimensions() != (image.width, image.height) {
            return Err(NianlaiError::InvalidInput(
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
        return Task::ready(Err(NianlaiError::Platform("找不到贴图所在的显示器".into())));
    };
    let work_area = display.visible_bounds();
    let origin = anchor.and_then(|anchor| {
        (ctx.window_actions.capture_display_id(anchor.monitor, cx) == Some(display.id())).then(
            || {
                let scale = dpi_scale(anchor.monitor);
                point(
                    px(anchor.selection.x as f32 / scale + PIN_OFFSET),
                    px(anchor.selection.y as f32 / scale + PIN_OFFSET),
                )
            },
        )
    });
    let bounds = pin_bounds(&pin.image, work_area, origin);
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
        move |window, cx| cx.new(|cx| PinView::new(pin, owner, runtime, request, window, cx)),
    );
    cx.spawn(async move |_| {
        opened
            .await
            .map(|(handle, _)| handle)
            .map_err(|err| NianlaiError::Platform(format!("无法打开置顶贴图：{err}")))
    })
}

fn pin_bounds(
    image: &CaptureImage,
    work_area: Bounds<Pixels>,
    origin: Option<Point<Pixels>>,
) -> Bounds<Pixels> {
    let aspect = image.width as f32 / image.height as f32;
    let width = (image.width as f32).min(PIN_INITIAL_EDGE.min(PIN_INITIAL_EDGE * aspect));
    let extent = fitted_size(aspect, width, work_area.size);
    let origin = origin
        .unwrap_or_else(|| work_area.center() - point(extent.width / 2.0, extent.height / 2.0));
    let x = origin
        .x
        .max(work_area.left())
        .min(work_area.right() - extent.width);
    let y = origin
        .y
        .max(work_area.top())
        .min(work_area.bottom() - extent.height);
    Bounds::new(point(x, y), extent)
}

fn fitted_size(aspect: f32, width: f32, limit: Size<Pixels>) -> Size<Pixels> {
    let width = width
        .max(1.0)
        .min(limit.width.as_f32().max(1.0))
        .min((limit.height.as_f32() * aspect).max(1.0));
    size(px(width), px((width / aspect).max(1.0)))
}

struct PinView {
    id: u64,
    pin: PreparedPin,
    runtime: Arc<CaptureRuntime>,
    focus: FocusHandle,
    hovered: bool,
    copying: bool,
    feedback: Option<&'static str>,
}

impl PinView {
    fn new(
        pin: PreparedPin,
        owner: Arc<CaptureWindows>,
        runtime: Arc<CaptureRuntime>,
        request: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("拈来贴图");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        cx.observe_window_activation(window, |_, _, cx| cx.notify())
            .detach();
        cx.on_release(move |view, cx| {
            owner.forget_pin(request);
            for tile in &view.pin.tiles {
                cx.drop_image(Arc::clone(&tile.image), None);
            }
        })
        .detach();
        Self {
            id: request,
            pin,
            runtime,
            focus,
            hovered: false,
            copying: false,
            feedback: None,
        }
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if self.copying {
            return;
        }
        self.copying = true;
        self.feedback = None;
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
                this.feedback = Some(if result.is_ok() {
                    "已复制"
                } else {
                    "复制失败"
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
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

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => window.remove_window(),
            "c" if event.keystroke.modifiers.control => self.copy(cx),
            "+" | "=" => self.resize(1.25, window, cx),
            "-" => self.resize(0.8, window, cx),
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
        let controls = self.hovered || window.is_window_active();
        let (sx, sy) = (
            viewport.width.as_f32() / image.width as f32,
            viewport.height.as_f32() / image.height as f32,
        );
        let fill = cx.theme().background;
        let radius = design_tokens(cx).button_radius;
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
            .on_hover(cx.listener(|this, hovered, _, cx| {
                this.hovered = *hovered;
                cx.notify();
            }))
            .child(
                div()
                    .id("pin-drag")
                    .absolute()
                    .inset_0()
                    .window_control_area(WindowControlArea::Drag)
                    .children(tiles),
            )
            .when(controls, |view| {
                view.child(
                    div()
                        .id("pin-controls")
                        .role(Role::Toolbar)
                        .absolute()
                        .top(px(4.0))
                        .right(px(4.0))
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .gap_1()
                        .max_w_full()
                        .block_mouse_except_scroll()
                        .rounded(px(radius))
                        .bg(fill)
                        .children(
                            self.feedback
                                .map(|message| div().text_xs().p_1().child(message)),
                        )
                        .child(
                            ghost_button("pin-copy", "复制", cx)
                                .small()
                                .disabled(self.copying)
                                .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                        )
                        .child(
                            ghost_button("pin-decrease", "−", cx)
                                .small()
                                .accessibility_label("缩小")
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.resize(0.8, window, cx)),
                                ),
                        )
                        .child(
                            ghost_button("pin-increase", "+", cx)
                                .small()
                                .accessibility_label("放大")
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.resize(1.25, window, cx)
                                    }),
                                ),
                        )
                        .child(
                            ghost_button("pin-close", "关闭", cx)
                                .small()
                                .on_click(cx.listener(|_, _, window, _| window.remove_window())),
                        ),
                )
            })
    }
}
