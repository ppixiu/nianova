//! Standalone editable OCR result window with engine/language switching and model guidance.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, DisplayId, Entity, FocusHandle,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Pixels, Point, Render,
    Role, StatefulInteractiveElement as _, Styled as _, Task, TitlebarOptions, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, open_window, point,
    px, size,
};
use nianova_ext_sdk::{
    NianovaError, OCR_ENGINE_SYSTEM, OCR_LANGUAGE_AUTO, OcrEngineInfo, OcrEngineStatus, OcrImage,
    OcrRequest, OcrResult, OcrStatusSubscription, Result,
};
use nianova_ui_sdk::design::{
    design_tokens, primary_button, progress_bar, secondary_button, status_badge,
};

use crate::ui::{CaptureWindows, dropdown_select_button};
use crate::{CaptureRuntime, CaptureService, merge_line_breaks};

const OCR_WINDOW_DEFAULT_WIDTH: f32 = 480.0;
const OCR_WINDOW_DEFAULT_HEIGHT: f32 = 360.0;
const NOTICE_DURATION: Duration = Duration::from_millis(1800);
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(350);

#[derive(Clone, Copy)]
pub(crate) enum ModelAction {
    Download,
    Cancel,
    Delete,
}

pub(crate) struct OcrWindowAnchor {
    /// Preferred top-left origin in logical pixels on `display_id` (or the active display).
    pub origin: Point<Pixels>,
    pub display_id: Option<DisplayId>,
}

pub(crate) fn ocr_engine_status_label(status: &OcrEngineStatus) -> String {
    match status {
        OcrEngineStatus::Ready => "已就绪".to_owned(),
        OcrEngineStatus::MissingModel { required_bytes } => {
            format!("未下载 (~{} MB)", format_mb(*required_bytes))
        }
        OcrEngineStatus::Downloading {
            downloaded_bytes,
            total_bytes,
        } => {
            format!(
                "下载中 {}%",
                download_progress_percent(*downloaded_bytes, *total_bytes)
            )
        }
        OcrEngineStatus::Unavailable { .. } => "不可用".to_owned(),
    }
}

pub(crate) fn download_progress_percent(downloaded: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    ((downloaded as f64 * 100.0) / total as f64)
        .round()
        .clamp(0.0, 100.0) as u64
}

pub(crate) fn format_mb(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if (mb - mb.round()).abs() < 0.05 {
        format!("{mb:.0}")
    } else {
        format!("{mb:.1}")
    }
}

pub(crate) fn open_ocr_window(
    image: OcrImage,
    anchor: Option<OcrWindowAnchor>,
    owner: Arc<CaptureWindows>,
    runtime: Arc<CaptureRuntime>,
    service: Arc<CaptureService>,
    request: u64,
    cx: &mut App,
) -> Task<Result<AnyWindowHandle>> {
    let preferred = anchor
        .as_ref()
        .and_then(|anchor| anchor.display_id)
        .and_then(|id| cx.displays().into_iter().find(|display| display.id() == id));
    let active = cx.active_window().and_then(|handle| {
        handle
            .update(cx, |_, window, cx| window.display(cx))
            .ok()
            .flatten()
    });
    let Some(display) = preferred.or(active).or_else(|| cx.primary_display()) else {
        return Task::ready(Err(NianovaError::Platform(
            "找不到文字识别结果窗口所在的显示器".into(),
        )));
    };
    let work_area = display.visible_bounds();
    let max_w = (work_area.size.width.as_f32() * 0.95).max(240.0);
    let max_h = (work_area.size.height.as_f32() * 0.9).max(200.0);
    let width = px(OCR_WINDOW_DEFAULT_WIDTH.min(max_w));
    let height = px(OCR_WINDOW_DEFAULT_HEIGHT.min(max_h));
    let size = size(width, height);
    let origin = anchor.map_or_else(
        || work_area.center() - point(width / 2.0, height / 2.0),
        |anchor| anchor.origin,
    );
    let x = origin
        .x
        .max(work_area.left())
        .min((work_area.right() - width).max(work_area.left()));
    let y = origin
        .y
        .max(work_area.top())
        .min((work_area.bottom() - height).max(work_area.top()));
    let bounds = Bounds::new(point(x, y), size);

    let opened = open_window(
        WindowOptions {
            kind: WindowKind::Normal,
            titlebar: Some(TitlebarOptions {
                title: Some("文字识别 (OCR)".into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            show: true,
            focus: true,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            display_id: Some(display.id()),
            is_movable: true,
            is_resizable: true,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Opaque,
            ..Default::default()
        },
        cx,
        move |window, cx| {
            cx.new(|cx| OcrResultView::new(image, owner, runtime, service, request, window, cx))
        },
    );
    cx.spawn(async move |_| {
        opened
            .await
            .map(|(handle, _)| handle)
            .map_err(|err| NianovaError::Platform(format!("无法打开文字识别窗口：{err}")))
    })
}

pub(crate) struct OcrResultView {
    owner: Arc<CaptureWindows>,
    request: u64,
    runtime: Arc<CaptureRuntime>,
    service: Arc<CaptureService>,
    image: OcrImage,
    engines: Vec<OcrEngineInfo>,
    selected_engine: String,
    language: String,
    input: Entity<TextareaState>,
    focus: FocusHandle,
    job_seq: u64,
    recognizing: bool,
    raw_text: String,
    merge_lines: bool,
    elapsed_ms: Option<u64>,
    last_error: Option<String>,
    notice: Option<String>,
    notice_seq: u64,
    status_subscription: Option<OcrStatusSubscription>,
}

impl OcrResultView {
    fn new(
        image: OcrImage,
        owner: Arc<CaptureWindows>,
        runtime: Arc<CaptureRuntime>,
        service: Arc<CaptureService>,
        request: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("文字识别 (OCR)");
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("识别结果将显示在此处，可直接编辑…")
        });
        let engines = runtime.ocr.list_engines();
        let config = service.config();
        let selected_engine = if engines.iter().any(|engine| engine.id == config.ocr_engine) {
            config.ocr_engine
        } else {
            engines
                .first()
                .map(|engine| engine.id.clone())
                .unwrap_or_else(|| OCR_ENGINE_SYSTEM.to_owned())
        };
        let language = initial_language(&engines, &selected_engine, &config.ocr_language);

        let dirty = Arc::new(AtomicBool::new(false));
        let status_subscription = runtime
            .ocr
            .subscribe_status({
                let dirty = Arc::clone(&dirty);
                Arc::new(move || {
                    dirty.store(true, Ordering::SeqCst);
                })
            })
            .ok();

        cx.on_release(|this, _cx| {
            this.owner.forget_ocr_window(this.request);
            drop(this.status_subscription.take());
        })
        .detach();

        let window_handle: AnyWindowHandle = window.window_handle();
        let poll_runtime = Arc::clone(&runtime);
        cx.spawn(async move |weak_view, cx| {
            loop {
                cx.background_executor().timer(STATUS_POLL_INTERVAL).await;
                if !poll_runtime.is_active() {
                    break;
                }
                let status_dirty = dirty.swap(false, Ordering::SeqCst);
                if !status_dirty {
                    continue;
                }
                let alive = window_handle
                    .update(cx, |_, window, cx| {
                        weak_view.update(cx, |this, cx| {
                            this.refresh_engine_statuses(status_dirty, window, cx)
                        })
                    })
                    .ok()
                    .and_then(|result| result.ok())
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();

        let mut view = Self {
            owner,
            request,
            runtime,
            service,
            image,
            engines,
            selected_engine,
            language,
            input,
            focus,
            job_seq: 0,
            recognizing: false,
            raw_text: String::new(),
            merge_lines: false,
            elapsed_ms: None,
            last_error: None,
            notice: None,
            notice_seq: 0,
            status_subscription,
        };
        view.start_recognition(window, cx);
        view
    }

    fn selected_status(&self) -> Option<OcrEngineStatus> {
        self.engines
            .iter()
            .find(|engine| engine.id == self.selected_engine)
            .map(|engine| engine.status.clone())
    }

    fn refresh_engine_statuses(
        &mut self,
        status_dirty: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.runtime.is_active() {
            return false;
        }
        let downloading = self
            .engines
            .iter()
            .any(|engine| matches!(engine.status, OcrEngineStatus::Downloading { .. }));
        if !status_dirty && !downloading {
            return true;
        }
        let previous_status = self.selected_status();
        let next_engines = self.runtime.ocr.list_engines();
        if !next_engines.is_empty() {
            let now_ready = next_engines
                .iter()
                .find(|engine| engine.id == self.selected_engine)
                .is_some_and(|engine| matches!(engine.status, OcrEngineStatus::Ready));
            let was_waiting = matches!(
                previous_status,
                Some(OcrEngineStatus::Downloading { .. } | OcrEngineStatus::MissingModel { .. })
            );
            self.engines = next_engines;
            if was_waiting && now_ready && !self.recognizing {
                self.start_recognition(window, cx);
                return true;
            }
        }
        cx.notify();
        true
    }

    fn start_recognition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.job_seq += 1;
        let seq = self.job_seq;
        self.merge_lines = false;
        self.last_error = None;
        self.notice = None;
        let status = self.selected_status();
        if matches!(
            status,
            Some(
                OcrEngineStatus::MissingModel { .. }
                    | OcrEngineStatus::Downloading { .. }
                    | OcrEngineStatus::Unavailable { .. }
            )
        ) {
            self.recognizing = false;
            cx.notify();
            return;
        }
        if !self.runtime.is_active() {
            self.recognizing = false;
            return;
        }
        self.recognizing = true;
        cx.notify();
        let request = OcrRequest {
            image: self.image.clone(),
            engine_id: Some(self.selected_engine.clone()),
            language: if self.language.trim().is_empty() {
                None
            } else {
                Some(self.language.clone())
            },
        };
        let ocr = Arc::clone(&self.runtime.ocr);
        let task = cx
            .background_executor()
            .spawn(async move { ocr.recognize(request) });
        let window_handle: AnyWindowHandle = window.window_handle();
        cx.spawn(async move |weak_view, cx| {
            let result = task.await;
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = weak_view.update(cx, |this, cx| {
                    if seq != this.job_seq || !this.runtime.is_active() {
                        return;
                    }
                    this.apply_recognition_result(result, window, cx);
                });
            });
        })
        .detach();
    }

    fn apply_recognition_result(
        &mut self,
        result: Result<OcrResult>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.recognizing = false;
        match result {
            Ok(res) => {
                self.raw_text = res.text;
                self.elapsed_ms = Some(res.elapsed_ms);
                self.merge_lines = false;
                let text = self.raw_text.clone();
                self.input
                    .update(cx, |state, cx| state.set_value(text.clone(), window, cx));
                if !text.is_empty() && self.service.config().ocr_auto_copy {
                    match self.runtime.clipboard.write_text(&text) {
                        Ok(()) => self.show_notice("已自动复制", cx),
                        Err(err) => {
                            self.last_error = Some(format!("自动复制失败：{err}"));
                        }
                    }
                }
            }
            Err(err) => {
                self.raw_text.clear();
                self.elapsed_ms = None;
                self.input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.last_error = Some(format!("文字识别失败：{err}"));
            }
        }
        cx.notify();
    }

    fn select_engine(&mut self, engine_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_engine == engine_id {
            return;
        }
        self.selected_engine = engine_id;
        // Re-query host engines so system OCR language changes (5s cache TTL) are reflected
        // when switching back to the system engine.
        let next_engines = self.runtime.ocr.list_engines();
        if !next_engines.is_empty() {
            self.engines = next_engines;
        }
        if let Some(engine) = self
            .engines
            .iter()
            .find(|engine| engine.id == self.selected_engine)
            && !engine.languages.is_empty()
            && !engine
                .languages
                .iter()
                .any(|lang| lang.tag == self.language)
        {
            self.language = preferred_language_tag(&engine.languages);
        }
        self.start_recognition(window, cx);
    }

    fn select_language(&mut self, tag: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.language == tag {
            return;
        }
        self.language = tag;
        self.start_recognition(window, cx);
    }

    fn toggle_merge_lines(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.raw_text.is_empty() {
            return;
        }
        let next = if self.merge_lines {
            self.raw_text.clone()
        } else {
            merge_line_breaks(&self.raw_text)
        };
        self.merge_lines = !self.merge_lines;
        self.input
            .update(cx, |state, cx| state.set_value(next, window, cx));
        cx.notify();
    }

    fn copy_all(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        match self.runtime.clipboard.write_text(&text) {
            Ok(()) => self.show_notice("已复制", cx),
            Err(err) => {
                self.last_error = Some(format!("复制失败：{err}"));
                cx.notify();
            }
        }
    }

    fn run_model_action(&mut self, action: ModelAction, engine_id: &str, cx: &mut Context<Self>) {
        let ocr = Arc::clone(&self.runtime.ocr);
        let id = engine_id.to_owned();
        let task = cx.background_executor().spawn(async move {
            match action {
                ModelAction::Download => ocr.start_model_download(&id),
                ModelAction::Cancel => ocr.cancel_model_download(&id),
                ModelAction::Delete => ocr.delete_model(&id),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if !this.runtime.is_active() {
                    return;
                }
                match result {
                    Ok(()) => {
                        this.engines = this.runtime.ocr.list_engines();
                    }
                    Err(err) => {
                        this.last_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_notice(&mut self, message: &'static str, cx: &mut Context<Self>) {
        self.notice_seq += 1;
        let seq = self.notice_seq;
        self.notice = Some(message.to_owned());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE_DURATION).await;
            let _ = this.update(cx, |this, cx| {
                if this.notice_seq == seq {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape"
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
        {
            cx.stop_propagation();
            window.remove_window();
        }
    }

    fn status_text(&self, cx: &App) -> String {
        if self.recognizing {
            "正在识别…".to_owned()
        } else if let Some(notice) = &self.notice {
            notice.clone()
        } else if let Some(ms) = self.elapsed_ms {
            let count = self.input.read(cx).value().chars().count();
            format!("共 {count} 字 · {ms} ms")
        } else {
            String::new()
        }
    }

    fn render_guidance(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let status = self.selected_status()?;
        let theme = cx.theme();
        let tokens = design_tokens(cx);
        let banner_bg = theme.secondary;
        let banner_border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let engine_id = self.selected_engine.clone();
        match status {
            OcrEngineStatus::MissingModel { required_bytes } => {
                let download_id = engine_id.clone();
                let button = primary_button("ocr-guidance-download", "立即下载", cx)
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_model_action(ModelAction::Download, &download_id, cx);
                    }));
                Some(
                    div()
                        .mx_3()
                        .mt_2()
                        .mb_1()
                        .p_3()
                        .rounded(px(tokens.card_radius.min(12.0)))
                        .bg(banner_bg)
                        .border_1()
                        .border_color(banner_border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_medium()
                                        .text_color(fg)
                                        .child("该离线模型尚未安装"),
                                )
                                .child(div().text_xs().text_color(muted).child(format!(
                                    "下载完成后将自动识别当前截图（约 {} MB）",
                                    format_mb(required_bytes)
                                ))),
                        )
                        .child(button)
                        .into_any_element(),
                )
            }
            OcrEngineStatus::Downloading {
                downloaded_bytes,
                total_bytes,
            } => {
                let percent = download_progress_percent(downloaded_bytes, total_bytes);
                let cancel_id = engine_id.clone();
                let button = secondary_button("ocr-guidance-cancel-download", "取消", cx)
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_model_action(ModelAction::Cancel, &cancel_id, cx);
                    }));
                Some(
                    div()
                        .mx_3()
                        .mt_2()
                        .mb_1()
                        .p_3()
                        .rounded(px(tokens.card_radius.min(12.0)))
                        .bg(banner_bg)
                        .border_1()
                        .border_color(banner_border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(div().text_sm().text_color(fg).child(format!(
                                    "正在下载模型… {} MB / {} MB ({percent}%)",
                                    format_mb(downloaded_bytes),
                                    format_mb(total_bytes)
                                )))
                                .child(
                                    progress_bar("ocr-win-dl-progress", percent as f32).w_full(),
                                ),
                        )
                        .child(button)
                        .into_any_element(),
                )
            }
            OcrEngineStatus::Unavailable { reason } => Some(
                div()
                    .mx_3()
                    .mt_2()
                    .mb_1()
                    .p_2p5()
                    .rounded(px(tokens.chip_radius.min(8.0)))
                    .bg(banner_bg)
                    .border_1()
                    .border_color(banner_border)
                    .text_xs()
                    .text_color(muted)
                    .child(format!("当前引擎不可用：{reason}"))
                    .into_any_element(),
            ),
            OcrEngineStatus::Ready => None,
        }
    }
}

impl Render for OcrResultView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let fg = theme.foreground;
        let surface = theme.secondary;
        let chip_radius = design_tokens(cx).chip_radius;

        let current_engine_label = self
            .engines
            .iter()
            .find(|e| e.id == self.selected_engine)
            .map(|engine| engine.display_name.clone())
            .unwrap_or_else(|| self.selected_engine.clone());
        let engines = self.engines.clone();
        let selected_engine_id = self.selected_engine.clone();
        let engine_view = cx.entity().downgrade();
        let engine_select = dropdown_select_button(
            "ocr-engine-select",
            current_engine_label.clone(),
            label_text(&current_engine_label, true),
            195.0,
            move |menu, _, _| {
                let mut menu = menu.min_w(px(220.0)).max_h(px(320.0));
                for engine in &engines {
                    let selected = engine.id == selected_engine_id;
                    let item_label = match &engine.status {
                        OcrEngineStatus::Ready => engine.display_name.clone(),
                        OcrEngineStatus::MissingModel { .. } => {
                            format!("{}（未下载）", engine.display_name)
                        }
                        OcrEngineStatus::Downloading { .. } => {
                            format!(
                                "{} · {}",
                                engine.display_name,
                                ocr_engine_status_label(&engine.status)
                            )
                        }
                        OcrEngineStatus::Unavailable { .. } => {
                            format!("{}（不可用）", engine.display_name)
                        }
                    };
                    let engine_id = engine.id.clone();
                    let view = engine_view.clone();
                    menu = menu.item(PopupMenuItem::new(item_label).checked(selected).on_click(
                        move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.select_engine(engine_id.clone(), window, cx);
                            });
                        },
                    ));
                }
                menu
            },
            cx,
        );

        let selected_langs = self
            .engines
            .iter()
            .find(|engine| engine.id == self.selected_engine)
            .map(|engine| engine.languages.clone())
            .unwrap_or_default();
        let show_languages = selected_langs.len() > 1;
        let language_badge = if !show_languages
            && self
                .engines
                .iter()
                .find(|engine| engine.id == self.selected_engine)
                .is_some_and(|engine| engine.requires_model)
        {
            let badge_label = selected_langs
                .first()
                .map(|lang| lang.display_name.as_str())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or("自动（中文 / 英文）");
            Some(
                div()
                    .id("ocr-offline-lang-badge")
                    .flex_shrink_0()
                    .child(status_badge(badge_label, cx))
                    .into_any_element(),
            )
        } else {
            None
        };
        let current_lang = self.language.clone();
        let lang_select = show_languages.then(|| {
            let lang_label = selected_langs
                .iter()
                .find(|lang| lang.tag == current_lang)
                .map(|lang| lang.display_name.clone())
                .unwrap_or_else(|| current_lang.clone());
            let langs = selected_langs.clone();
            let lang_view = cx.entity().downgrade();
            dropdown_select_button(
                "ocr-lang-select",
                lang_label,
                "选择识别语言",
                150.0,
                move |menu, _, _| {
                    let mut menu = menu.min_w(px(170.0)).max_h(px(320.0));
                    for lang in &langs {
                        let selected = lang.tag == current_lang;
                        let tag = lang.tag.clone();
                        let view = lang_view.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.display_name.clone())
                                .checked(selected)
                                .on_click(move |_, window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.select_language(tag.clone(), window, cx);
                                    });
                                }),
                        );
                    }
                    menu
                },
                cx,
            )
        });

        let status_text = self.status_text(cx);
        let header = div()
            .px_3()
            .py_2p5()
            .border_b_1()
            .border_color(border)
            .flex()
            .items_center()
            .justify_between()
            .gap_2p5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(engine_select)
                    .when_some(lang_select, |this, select| this.child(select))
                    .when_some(language_badge, |this, badge| this.child(badge)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(muted)
                    .child(status_text),
            );

        let guidance = self.render_guidance(cx);
        let error_banner = self.last_error.as_ref().map(|err| {
            div()
                .mx_3()
                .mb_2()
                .px_2p5()
                .py_1p5()
                .rounded(px(chip_radius))
                .bg(surface)
                .text_xs()
                .text_color(danger)
                .child(err.clone())
        });
        let current_text = self.input.read(cx).value();
        let empty_hint =
            (!self.recognizing && self.last_error.is_none() && current_text.trim().is_empty())
                .then(|| {
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("未识别到文字，可在下方直接输入编辑，或切换引擎/语言后重试。")
                });

        let merge_label = if self.merge_lines {
            "恢复原文"
        } else {
            "去除换行"
        };
        let merge_disabled = self.raw_text.is_empty();
        let footer = div()
            .px_3()
            .py_2p5()
            .border_t_1()
            .border_color(border)
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .child(
                primary_button("ocr-copy-all", "复制全部", cx)
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| this.copy_all(cx))),
            )
            .child(
                secondary_button("ocr-toggle-merge", merge_label, cx)
                    .small()
                    .disabled(merge_disabled)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_merge_lines(window, cx);
                    })),
            )
            .child(
                secondary_button("ocr-rerun", "重新识别", cx)
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_recognition(window, cx);
                    })),
            )
            .child(div().flex_1())
            .child(
                secondary_button("ocr-close", "关闭", cx)
                    .small()
                    .tooltip("关闭 (Esc)")
                    .on_click(|_, window, _| window.remove_window()),
            );

        div()
            .id("ocr-result-root")
            .role(Role::Region)
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(fg)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(header)
            .children(guidance)
            .children(error_banner)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_3()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(empty_hint)
                    .child(
                        div().flex_1().min_h_0().w_full().child(
                            Textarea::new(&self.input)
                                .h_full()
                                .w_full()
                                .aria_label("OCR 识别结果"),
                        ),
                    ),
            )
            .child(footer)
    }
}

fn label_text(name: &str, selected: bool) -> String {
    if selected {
        format!("{name}（当前引擎）")
    } else {
        name.to_owned()
    }
}

fn preferred_language_tag(languages: &[nianova_ext_sdk::OcrLanguageInfo]) -> String {
    languages
        .iter()
        .find(|lang| lang.tag == OCR_LANGUAGE_AUTO)
        .or_else(|| languages.first())
        .map(|lang| lang.tag.clone())
        .unwrap_or_else(|| OCR_LANGUAGE_AUTO.to_owned())
}

fn initial_language(engines: &[OcrEngineInfo], selected_engine: &str, configured: &str) -> String {
    let Some(engine) = engines.iter().find(|engine| engine.id == selected_engine) else {
        return if configured.trim().is_empty() {
            OCR_LANGUAGE_AUTO.to_owned()
        } else {
            configured.to_owned()
        };
    };
    if engine.languages.is_empty() {
        return OCR_LANGUAGE_AUTO.to_owned();
    }
    if engine.languages.iter().any(|lang| lang.tag == configured) {
        configured.to_owned()
    } else {
        preferred_language_tag(&engine.languages)
    }
}

#[cfg(test)]
mod tests {
    use nianova_ext_sdk::{OcrEngineInfo, OcrEngineStatus, OcrLanguageInfo};

    use super::{
        download_progress_percent, format_mb, initial_language, label_text,
        ocr_engine_status_label, preferred_language_tag,
    };

    fn engine(id: &str, status: OcrEngineStatus, tags: &[&str]) -> OcrEngineInfo {
        OcrEngineInfo {
            id: id.to_owned(),
            display_name: format!("Engine {id}"),
            description: String::new(),
            requires_model: false,
            installed_bytes: None,
            status,
            languages: tags
                .iter()
                .map(|tag| OcrLanguageInfo {
                    tag: (*tag).to_owned(),
                    display_name: (*tag).to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn format_mb_formats_integers_and_fractions() {
        let mb = 1024 * 1024_u64;
        assert_eq!(format_mb(0), "0");
        assert_eq!(format_mb(20 * mb), "20");
        assert_eq!(format_mb(mb + mb / 2), "1.5");
        // Rust's float formatting uses round-half-to-even for exact .25 ties.
        assert_eq!(format_mb(3 * mb + mb / 4), "3.2");
        // Within 0.05 MB of a whole number, round to the integer label.
        assert_eq!(format_mb(mb + mb / 25), "1");
    }

    #[test]
    fn download_progress_percent_handles_zero_overflow_and_clamps() {
        assert_eq!(download_progress_percent(0, 0), 0);
        assert_eq!(download_progress_percent(10, 0), 0);
        assert_eq!(download_progress_percent(0, 100), 0);
        assert_eq!(download_progress_percent(50, 100), 50);
        assert_eq!(download_progress_percent(25, 200), 13);
        assert_eq!(download_progress_percent(100, 100), 100);
        assert_eq!(download_progress_percent(150, 100), 100);
        assert_eq!(download_progress_percent(u64::MAX, u64::MAX), 100);
    }

    #[test]
    fn ocr_engine_status_label_covers_all_states() {
        let mb = 1024 * 1024_u64;
        assert_eq!(ocr_engine_status_label(&OcrEngineStatus::Ready), "已就绪");
        assert_eq!(
            ocr_engine_status_label(&OcrEngineStatus::MissingModel {
                required_bytes: 15 * mb,
            }),
            "未下载 (~15 MB)"
        );
        assert_eq!(
            ocr_engine_status_label(&OcrEngineStatus::Downloading {
                downloaded_bytes: 1,
                total_bytes: 4,
            }),
            "下载中 25%"
        );
        assert_eq!(
            ocr_engine_status_label(&OcrEngineStatus::Unavailable {
                reason: "missing dll".into(),
            }),
            "不可用"
        );
    }

    #[test]
    fn language_selection_prefers_configured_then_auto_then_first() {
        let engines = vec![
            engine(
                "sys",
                OcrEngineStatus::Ready,
                &["auto", "zh-Hans-CN", "en-US"],
            ),
            engine("local", OcrEngineStatus::Ready, &["en-US", "ja-JP"]),
            engine("none", OcrEngineStatus::Ready, &[]),
        ];
        assert_eq!(preferred_language_tag(&engines[0].languages), "auto");
        assert_eq!(preferred_language_tag(&engines[1].languages), "en-US");
        assert_eq!(preferred_language_tag(&[]), "auto");

        assert_eq!(
            initial_language(&engines, "sys", "zh-Hans-CN"),
            "zh-Hans-CN"
        );
        assert_eq!(initial_language(&engines, "sys", "fr-FR"), "auto");
        assert_eq!(initial_language(&engines, "local", "zh-Hans-CN"), "en-US");
        assert_eq!(initial_language(&engines, "none", "zh-Hans-CN"), "auto");
        assert_eq!(initial_language(&engines, "missing", "ja-JP"), "ja-JP");
        assert_eq!(initial_language(&engines, "missing", "   "), "auto");

        assert_eq!(label_text("系统 OCR", true), "系统 OCR（当前引擎）");
        assert_eq!(label_text("系统 OCR", false), "系统 OCR");
    }

    #[test]
    fn offline_model_language_linkage_falls_back_to_auto_zh_en_label() {
        let sys = engine(
            "system",
            OcrEngineStatus::Ready,
            &["auto", "zh-Hans", "en-US"],
        );
        let mut offline = engine("local", OcrEngineStatus::Ready, &["auto"]);
        offline.requires_model = true;
        offline.languages[0].display_name = "自动（中文 / 英文）".to_owned();

        // Switching from system engine with a concrete tag to an offline model normalizes to auto.
        assert_eq!(
            initial_language(&[sys.clone(), offline.clone()], "local", "zh-Hans"),
            "auto"
        );
        assert_eq!(
            initial_language(&[sys, offline.clone()], "local", "en-US"),
            "auto"
        );
        assert_eq!(preferred_language_tag(&offline.languages), "auto");
        assert_eq!(offline.languages[0].display_name, "自动（中文 / 英文）");

        // A system language list that gained en-US after refresh is respected as a configured tag.
        let sys_refreshed = engine(
            "system",
            OcrEngineStatus::Ready,
            &["auto", "zh-Hans", "en-US"],
        );
        assert_eq!(
            initial_language(&[sys_refreshed], "system", "en-US"),
            "en-US"
        );
    }
}
