//! Independent, movable desktop pins rendered from the same sRGB data as exports.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, FocusHandle, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, ObjectFit, ParentElement as _, Pixels, Point, Render,
    Role, ScrollDelta, ScrollEvent, Size, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea,
    WindowKind, WindowOptions, div, img, open_window, point, px, size,
};
use nianova_ext_sdk::{ClipboardPayload, NianovaError, Result, ScreenMonitor, ScreenRect};
use nianova_ui_sdk::design::design_tokens;
use nianova_ui_sdk::{WindowCornerPreference, WindowSlotContext, prompt_save_png};

use crate::overlay::{PlacedImage, display_images};
use crate::ui::{CaptureWindows, dpi_scale};
use crate::{CaptureImage, CaptureRuntime};

const PIN_MAX_WORK_AREA_RATIO: f32 = 0.85;
const PIN_MIN_EDGE: f32 = 24.0;
const PIN_OFFSET: f32 = 12.0;
const PIN_WHEEL_ZOOM_FACTOR: f32 = 1.12;
const PIN_TOAST_DURATION: Duration = Duration::from_millis(1600);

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
            cx.new(|cx| PinView::new(pin, initial_scale, owner, runtime, request, window, cx))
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
    focus: FocusHandle,
    copying: bool,
    saving: bool,
    feedback: Option<&'static str>,
    feedback_seq: u64,
}

impl PinView {
    fn new(
        pin: PreparedPin,
        initial_scale: f32,
        owner: Arc<CaptureWindows>,
        runtime: Arc<CaptureRuntime>,
        request: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Nianova 贴图");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let release_owner = Arc::clone(&owner);
        cx.on_release(move |view, cx| {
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
            focus,
            copying: false,
            saving: false,
            feedback: None,
            feedback_seq: 0,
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
        let dy = match event.delta {
            ScrollDelta::Lines(delta) | ScrollDelta::Pages(delta) => delta.y,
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
        let weak_pin = cx.entity().downgrade();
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
            // Consume right mouse-up over the caption drag region so Windows never opens its
            // native system titlebar menu; ContextMenu opens on right mouse-down.
            .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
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
            .context_menu(move |menu, _, cx| {
                let (copying, saving) = weak_pin
                    .read_with(cx, |pin, _| (pin.copying, pin.saving))
                    .unwrap_or((false, false));
                let copy_pin = weak_pin.clone();
                let save_pin = weak_pin.clone();
                let ocr_pin = weak_pin.clone();
                let zoom_in_pin = weak_pin.clone();
                let zoom_out_pin = weak_pin.clone();
                let reset_pin = weak_pin.clone();
                menu.item(PopupMenuItem::new("复制图片").disabled(copying).on_click(
                    move |_, _, cx| {
                        let _ = copy_pin.update(cx, |pin, cx| pin.copy(cx));
                    },
                ))
                .item(PopupMenuItem::new("另存为 PNG…").disabled(saving).on_click(
                    move |_, _, cx| {
                        let _ = save_pin.update(cx, |pin, cx| pin.save(cx));
                    },
                ))
                .item(
                    PopupMenuItem::new("识别文字 (OCR)").on_click(move |_, window, cx| {
                        let _ = ocr_pin.update(cx, |pin, cx| {
                            pin.owner.ocr_pin_image(pin.pin.image.clone(), window, cx);
                        });
                    }),
                )
                .separator()
                .item(PopupMenuItem::new("放大").on_click(move |_, window, cx| {
                    let _ = zoom_in_pin.update(cx, |pin, cx| pin.resize(1.25, window, cx));
                }))
                .item(PopupMenuItem::new("缩小").on_click(move |_, window, cx| {
                    let _ = zoom_out_pin.update(cx, |pin, cx| pin.resize(0.8, window, cx));
                }))
                .item(
                    PopupMenuItem::new("实际大小 (100%)").on_click(move |_, window, cx| {
                        let _ = reset_pin.update(cx, |pin, cx| pin.reset_size(window, cx));
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("关闭贴图")
                        .danger()
                        .on_click(|_, window, _| window.remove_window()),
                )
            })
    }
}
