use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use cosmic_text::{Attrs, Buffer, Color, FontSystem, Metrics, Shaping, SwashCache};
use image::metadata::Orientation;
use image::{GenericImageView as _, ImageDecoder, ImageFormat, ImageReader, Limits};
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};
use nianova_ext_sdk::{
    HostFileReader, MAX_CAPTURE_PIXELS, NianovaError, OcrImage, Result, ScreenPoint, ScreenRect,
    ScreenSnapshot,
};
use parking_lot::Mutex;
use tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapPaint, PremultipliedColorU8,
    Stroke, Transform,
};

use crate::editor::{
    Annotation, Editor, RectFill, bottom_edge, from_edges, intersection, right_edge,
};

const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// Screenshot or pinned source image with an sRGB PNG representation.
#[derive(Clone, Debug)]
pub struct CaptureImage {
    pub png_bytes: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
}

/// A rendered annotation for preview, clipped to the selection in physical pixels.
pub struct AnnotationLayer {
    /// Bounds are relative to the selection origin.
    pub bounds: ScreenRect,
    /// Tightly packed, straight-alpha sRGB RGBA8, top row first.
    pub rgba: Vec<u8>,
}

struct Layer {
    bounds: ScreenRect,
    pixmap: Pixmap,
}

fn image_error(error: impl std::fmt::Display) -> NianovaError {
    NianovaError::InvalidInput(format!("无法处理图片：{error}"))
}

fn pixmap(width: u32, height: u32) -> Result<Pixmap> {
    Pixmap::new(width, height).ok_or_else(|| image_error("无效的图像尺寸"))
}

pub(crate) fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Result<CaptureImage> {
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
        let mut writer = encoder.write_header().map_err(image_error)?;
        writer.write_image_data(pixels).map_err(image_error)?;
        writer.finish().map_err(image_error)?;
    }
    Ok(CaptureImage {
        png_bytes: png_bytes.into(),
        width,
        height,
    })
}

/// Loads the first frame of a supported image through the host's bounded reader.
pub fn load_image_png(reader: &dyn HostFileReader, path: &Path) -> Result<CaptureImage> {
    let prefix = reader.read_prefix(path, MAX_IMAGE_BYTES)?;
    if prefix.truncated || prefix.bytes.len() > MAX_IMAGE_BYTES {
        return Err(image_error("文件超过 32 MiB"));
    }
    let input = ImageReader::new(Cursor::new(&prefix.bytes)).with_guessed_format()?;
    let format = input
        .format()
        .filter(|format| {
            matches!(
                format,
                ImageFormat::Png
                    | ImageFormat::Jpeg
                    | ImageFormat::Gif
                    | ImageFormat::WebP
                    | ImageFormat::Bmp
                    | ImageFormat::Ico
            )
        })
        .ok_or_else(|| image_error("不支持的图片格式"))?;
    let mut input = ImageReader::with_format(input.into_inner(), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_CAPTURE_PIXELS as u32);
    limits.max_image_height = Some(MAX_CAPTURE_PIXELS as u32);
    input.limits(limits);
    let mut decoder = input.into_decoder().map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    ScreenRect {
        x: 0,
        y: 0,
        width,
        height,
    }
    .checked_capture_pixels()?;
    let profile = decoder.icc_profile().ok().flatten();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut decoded = image::DynamicImage::from_decoder(decoder).map_err(image_error)?;
    if orientation != Orientation::NoTransforms {
        decoded.apply_orientation(orientation);
    }
    let (width, height) = decoded.dimensions();
    let rgba = match profile {
        None => decoded.into_rgba8().into_raw(),
        // Fall back to standard sRGB RGBA8 if an embedded ICC profile is CMYK or unsupported.
        Some(profile) => {
            convert_profile(&decoded, &profile).unwrap_or_else(|_| decoded.into_rgba8().into_raw())
        }
    };
    encode_png(width, height, &rgba)
}

fn convert_profile(decoded: &image::DynamicImage, profile: &[u8]) -> Result<Vec<u8>> {
    let source = ColorProfile::new_from_slice(profile).map_err(image_error)?;
    let destination = ColorProfile::new_srgb();
    if source.color_space == DataColorSpace::Gray {
        let (width, height) = (decoded.width(), decoded.height());
        let transform = source
            .create_transform_8bit(
                Layout::GrayAlpha,
                &destination,
                Layout::Rgba,
                TransformOptions::default(),
            )
            .map_err(image_error)?;
        let gray = decoded.to_luma_alpha8().into_raw();
        let mut rgba = vec![0; width as usize * height as usize * 4];
        transform.transform(&gray, &mut rgba).map_err(image_error)?;
        return Ok(rgba);
    }
    if source.color_space != DataColorSpace::Rgb {
        return Err(image_error("不支持此图片内嵌色彩配置"));
    }
    let transform = source
        .create_in_place_transform_8bit(Layout::Rgba, &destination, TransformOptions::default())
        .map_err(image_error)?;
    let mut rgba = decoded.to_rgba8().into_raw();
    transform.transform(&mut rgba).map_err(image_error)?;
    Ok(rgba)
}

/// The frozen desktop pixels already use the output color space.
fn crop(desktop: &ScreenSnapshot, selection: ScreenRect) -> Result<Pixmap> {
    let mut bitmap = pixmap(selection.width, selection.height)?;
    let dest = bitmap.pixels_mut();
    for frame in desktop.frames() {
        let monitor = frame.monitor().bounds;
        let Some(area) = intersection(selection, monitor) else {
            continue;
        };
        let sx = (i64::from(area.x) - i64::from(monitor.x)) as usize;
        let sy = (i64::from(area.y) - i64::from(monitor.y)) as usize;
        let dx = (i64::from(area.x) - i64::from(selection.x)) as usize;
        let dy = (i64::from(area.y) - i64::from(selection.y)) as usize;
        let width = area.width as usize;
        for row in 0..area.height as usize {
            let source_offset = ((sy + row) * monitor.width as usize + sx) * 4;
            let dest_offset = (dy + row) * selection.width as usize + dx;
            let source = &frame.rgba()[source_offset..source_offset + width * 4];
            for (source, dest) in source
                .as_chunks::<4>()
                .0
                .iter()
                .zip(&mut dest[dest_offset..dest_offset + width])
            {
                *dest = tiny_skia::ColorU8::from_rgba(source[0], source[1], source[2], source[3])
                    .premultiply();
            }
        }
    }
    Ok(bitmap)
}

/// Renders the current edits over the frozen selection and exports a single sRGB PNG.
pub fn compose_png(desktop: &ScreenSnapshot, editor: &Editor) -> Result<CaptureImage> {
    let selection = editor.selection();
    selection.checked_capture_pixels()?;
    let mut output = crop(desktop, selection)?;
    paint_annotations(desktop, editor, &mut output)?;
    encode_png(
        selection.width,
        selection.height,
        &output.take_demultiplied(),
    )
}

/// Crops the frozen selection for OCR, compositing only privacy-preserving mosaic layers so
/// annotation strokes and labels never interfere with text recognition.
pub fn crop_for_ocr(desktop: &ScreenSnapshot, editor: &Editor) -> Result<OcrImage> {
    let selection = editor.selection();
    selection.checked_capture_pixels()?;
    let mut output = crop(desktop, selection)?;
    for annotation in editor.annotations() {
        if !matches!(annotation, Annotation::Mosaic { .. }) {
            continue;
        }
        if let Some(layer) = render_layer(desktop, selection, annotation)? {
            output.draw_pixmap(
                layer.bounds.x,
                layer.bounds.y,
                layer.pixmap.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
    }
    OcrImage::new(
        selection.width,
        selection.height,
        output.take_demultiplied(),
    )
}

/// Decodes a pinned PNG image into straight-alpha RGBA8 pixels for OCR.
pub fn decode_png_for_ocr(image: &CaptureImage) -> Result<OcrImage> {
    ScreenRect {
        x: 0,
        y: 0,
        width: image.width,
        height: image.height,
    }
    .checked_capture_pixels()?;
    let decoded = image::load_from_memory_with_format(&image.png_bytes, ImageFormat::Png)
        .map_err(image_error)?
        .into_rgba8();
    if decoded.dimensions() != (image.width, image.height) {
        return Err(NianovaError::InvalidInput(
            "贴图尺寸与图像数据不一致".into(),
        ));
    }
    OcrImage::new(image.width, image.height, decoded.into_raw())
}

fn paint_annotations(desktop: &ScreenSnapshot, editor: &Editor, output: &mut Pixmap) -> Result<()> {
    let selection = editor.selection();
    for annotation in editor.annotations() {
        let Some(layer) = render_layer(desktop, selection, annotation)? else {
            continue;
        };
        output.draw_pixmap(
            layer.bounds.x,
            layer.bounds.y,
            layer.pixmap.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
    Ok(())
}

#[cfg(feature = "ui-gpui")]
pub(crate) fn render_annotations(
    desktop: &ScreenSnapshot,
    editor: &Editor,
) -> Result<Option<AnnotationLayer>> {
    if editor.annotations().is_empty() {
        return Ok(None);
    }
    let selection = editor.selection();
    selection.checked_capture_pixels()?;
    let mut image = pixmap(selection.width, selection.height)?;
    paint_annotations(desktop, editor, &mut image)?;
    Ok(Some(AnnotationLayer {
        bounds: local_selection(selection),
        rgba: image.take_demultiplied(),
    }))
}

/// Rasterizes one preview layer with the same geometry, colors and clipping as PNG export.
pub fn render_annotation_layer(
    desktop: &ScreenSnapshot,
    selection: ScreenRect,
    annotation: &Annotation,
) -> Result<Option<AnnotationLayer>> {
    selection.checked_capture_pixels()?;
    Ok(
        render_layer(desktop, selection, annotation)?.map(|layer| AnnotationLayer {
            bounds: layer.bounds,
            rgba: layer.pixmap.take_demultiplied(),
        }),
    )
}

fn local_selection(selection: ScreenRect) -> ScreenRect {
    ScreenRect {
        x: 0,
        y: 0,
        ..selection
    }
}

fn render_layer(
    desktop: &ScreenSnapshot,
    selection: ScreenRect,
    annotation: &Annotation,
) -> Result<Option<Layer>> {
    let clip = local_selection(selection);
    match annotation {
        Annotation::Mosaic { bounds, block_size } => {
            mosaic_layer(desktop, selection, *bounds, *block_size)
        }
        Annotation::Text {
            origin,
            value,
            color,
            font_size,
        } => text_layer(clip, *origin, value, *color, *font_size),
        _ => shape_layer(clip, annotation),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShapeFill {
    None,
    Translucent,
    Solid,
}

pub(crate) fn arrow_head_size(length: f32, stroke_width: f32) -> f32 {
    (length * 0.42).min((stroke_width * 4.0).max(12.0))
}

fn shape_layer(clip: ScreenRect, annotation: &Annotation) -> Result<Option<Layer>> {
    let (raw_width, color, mut fill_mode) = match annotation {
        Annotation::Rect {
            color,
            stroke_width,
            fill,
            ..
        } => {
            let mode = match fill {
                RectFill::Outline => ShapeFill::None,
                RectFill::Translucent => ShapeFill::Translucent,
                RectFill::Solid => ShapeFill::Solid,
            };
            (*stroke_width, *color, mode)
        }
        Annotation::Arrow {
            color,
            stroke_width,
            ..
        }
        | Annotation::Brush {
            color,
            stroke_width,
            ..
        } => (*stroke_width, *color, ShapeFill::None),
        _ => return Ok(None),
    };
    let stroke_width = f32::from(raw_width.max(1));
    let path = match annotation {
        Annotation::Rect { bounds, .. } => {
            let rect = tiny_skia::Rect::from_xywh(
                bounds.x as f32,
                bounds.y as f32,
                bounds.width as f32,
                bounds.height as f32,
            );
            let Some(rect) = rect else {
                return Ok(None);
            };
            let mut path = PathBuilder::new();
            path.push_rect(rect);
            path.finish()
        }
        Annotation::Arrow { start, end, .. } => arrow_path(*start, *end, stroke_width),
        Annotation::Brush { points, .. } => {
            let Some(first) = points.first() else {
                return Ok(None);
            };
            if points.iter().all(|p| p == first) {
                fill_mode = ShapeFill::Solid;
                PathBuilder::from_circle(
                    first.x as f32,
                    first.y as f32,
                    (stroke_width / 2.0).max(1.0),
                )
            } else {
                let mut path = PathBuilder::new();
                path.move_to(first.x as f32, first.y as f32);
                for point in &points[1..] {
                    path.line_to(point.x as f32, point.y as f32);
                }
                path.finish()
            }
        }
        _ => None,
    };
    let Some(path) = path else {
        return Ok(None);
    };
    let pad = if fill_mode == ShapeFill::Solid {
        2.0
    } else {
        (stroke_width * 0.5).ceil() + 2.0
    };
    let edges = path.bounds();
    let Some(bounds) = from_edges(
        ((edges.left() - pad).floor() as i64).max(i64::from(clip.x)),
        ((edges.top() - pad).floor() as i64).max(i64::from(clip.y)),
        ((edges.right() + pad).ceil() as i64).min(right_edge(clip)),
        ((edges.bottom() + pad).ceil() as i64).min(bottom_edge(clip)),
    ) else {
        return Ok(None);
    };
    let mut bitmap = pixmap(bounds.width, bounds.height)?;
    let mut paint = Paint::default();
    let [r, g, b] = color;
    let shift = Transform::from_translate(-(bounds.x as f32), -(bounds.y as f32));
    if fill_mode != ShapeFill::None {
        paint.set_color_rgba8(
            r,
            g,
            b,
            if fill_mode == ShapeFill::Translucent {
                72
            } else {
                255
            },
        );
        bitmap.fill_path(&path, &paint, FillRule::Winding, shift, None);
    }
    if fill_mode != ShapeFill::Solid {
        paint.set_color_rgba8(r, g, b, 255);
        bitmap.stroke_path(
            &path,
            &paint,
            &Stroke {
                width: stroke_width,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            },
            shift,
            None,
        );
    }
    Ok(Some(Layer {
        bounds,
        pixmap: bitmap,
    }))
}

fn arrow_path(start: ScreenPoint, end: ScreenPoint, stroke_width: f32) -> Option<tiny_skia::Path> {
    let (x, y) = (end.x as f32, end.y as f32);
    let (a, b) = (start.x as f32, start.y as f32);
    let dx = x - a;
    let dy = y - b;
    let length = dx.hypot(dy);
    if length == 0.0 {
        return None;
    }
    let size = arrow_head_size(length, stroke_width);
    let (ux, uy) = (dx / length * size, dy / length * size);
    let mut path = PathBuilder::new();
    path.move_to(a, b);
    path.line_to(x, y);
    path.move_to(x - ux - uy * 0.55, y - uy + ux * 0.55);
    path.line_to(x, y);
    path.line_to(x - ux + uy * 0.55, y - uy - ux * 0.55);
    path.finish()
}

fn mosaic_layer(
    desktop: &ScreenSnapshot,
    selection: ScreenRect,
    annotation: ScreenRect,
    block_size: u16,
) -> Result<Option<Layer>> {
    let Some(bounds) = intersection(local_selection(selection), annotation) else {
        return Ok(None);
    };
    let block_size = i64::from(block_size.clamp(4, 64));
    let mut bitmap = pixmap(bounds.width, bounds.height)?;
    let top = i64::from(bounds.y).div_euclid(block_size) * block_size;
    let left = i64::from(bounds.x).div_euclid(block_size) * block_size;
    for y in (top..bottom_edge(bounds)).step_by(block_size as usize) {
        for x in (left..right_edge(bounds)).step_by(block_size as usize) {
            let block = ScreenRect {
                x: x as i32,
                y: y as i32,
                width: block_size as u32,
                height: block_size as u32,
            };
            let sample = intersection(local_selection(selection), block)
                .expect("block intersects selection");
            let absolute = ScreenRect {
                x: selection.x + sample.x,
                y: selection.y + sample.y,
                ..sample
            };
            let Some(color) = average_frozen(desktop, absolute) else {
                continue;
            };
            let fill = intersection(bounds, block).expect("block intersects mosaic");
            for frame in desktop.frames() {
                let monitor = frame.monitor().bounds;
                let absolute_fill = ScreenRect {
                    x: selection.x + fill.x,
                    y: selection.y + fill.y,
                    ..fill
                };
                let Some(visible) = intersection(absolute_fill, monitor) else {
                    continue;
                };
                let start_x =
                    (i64::from(visible.x) - i64::from(selection.x) - i64::from(bounds.x)) as usize;
                let start_y =
                    (i64::from(visible.y) - i64::from(selection.y) - i64::from(bounds.y)) as usize;
                for row in 0..visible.height as usize {
                    let start = (start_y + row) * bounds.width as usize + start_x;
                    bitmap.pixels_mut()[start..start + visible.width as usize].fill(color);
                }
            }
        }
    }
    Ok(Some(Layer {
        bounds,
        pixmap: bitmap,
    }))
}

fn average_frozen(desktop: &ScreenSnapshot, block: ScreenRect) -> Option<PremultipliedColorU8> {
    let mut channels = [0_u32; 3];
    let mut samples = 0_u32;
    for y in i64::from(block.y)..bottom_edge(block) {
        for x in i64::from(block.x)..right_edge(block) {
            // Later frames are drawn above earlier ones when outputs are mirrored.
            let Some((frame, bounds)) = desktop.frames().iter().rev().find_map(|frame| {
                let bounds = frame.monitor().bounds;
                (x >= i64::from(bounds.x)
                    && x < right_edge(bounds)
                    && y >= i64::from(bounds.y)
                    && y < bottom_edge(bounds))
                .then_some((frame, bounds))
            }) else {
                continue;
            };
            let offset = (((y - i64::from(bounds.y)) as usize * bounds.width as usize)
                + (x - i64::from(bounds.x)) as usize)
                * 4;
            let pixel = &frame.rgba()[offset..offset + 4];
            if pixel[3] == 0 {
                continue;
            }
            for (sum, &component) in channels.iter_mut().zip(pixel) {
                *sum += u32::from(component);
            }
            samples += 1;
        }
    }
    if samples == 0 {
        return None;
    }
    let [r, g, b] = channels.map(|sum| ((sum + samples / 2) / samples) as u8);
    PremultipliedColorU8::from_rgba(r, g, b, 255)
}

// Shared lazily created font database and glyph cache across background worker threads
// while a session or export is active; release_font_cache frees it once idle.
static FONTS: Mutex<Option<(FontSystem, SwashCache)>> = Mutex::new(None);

/// Releases the process-wide font database and glyph cache so system fonts are not kept resident.
pub(crate) fn release_font_cache() {
    *FONTS.lock() = None;
}

#[cfg(test)]
pub(crate) fn fonts_cache_loaded() -> bool {
    FONTS.lock().is_some()
}

#[cfg(test)]
static FONTS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn fonts_test_guard() -> std::sync::MutexGuard<'static, ()> {
    FONTS_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn text_layer(
    clip: ScreenRect,
    origin: ScreenPoint,
    value: &str,
    color: [u8; 3],
    font_size: u16,
) -> Result<Option<Layer>> {
    if value.trim().is_empty()
        || i64::from(origin.x) >= right_edge(clip)
        || i64::from(origin.y) >= bottom_edge(clip)
    {
        return Ok(None);
    }
    let font_size = f32::from(font_size.clamp(10, 96));
    let line_height = (font_size * 1.23).round().max(font_size + 2.0);
    let mut guard = FONTS.lock();
    let (fonts, cache) = guard.get_or_insert_with(|| (FontSystem::new(), SwashCache::new()));
    let mut buffer = Buffer::new(fonts, Metrics::new(font_size, line_height));
    buffer.set_size(
        Some((right_edge(clip) - i64::from(origin.x)) as f32),
        Some((bottom_edge(clip) - i64::from(origin.y)) as f32),
    );
    buffer.set_text(value, &Attrs::new(), Shaping::Advanced, None);

    let [r, g, b] = color;
    let color = Color::rgb(r, g, b);
    // Measure actual glyph coverage before allocating a clipped annotation texture.
    let mut measured: Option<(i64, i64, i64, i64)> = None;
    let glyph_rect = |x: i32, y: i32, width: u32, height: u32| {
        let x = i64::from(origin.x) + i64::from(x);
        let y = i64::from(origin.y) + i64::from(y);
        from_edges(
            x.max(i64::from(clip.x)),
            y.max(i64::from(clip.y)),
            (x + i64::from(width)).min(right_edge(clip)),
            (y + i64::from(height)).min(bottom_edge(clip)),
        )
    };
    buffer.draw(fonts, cache, color, |x, y, width, height, pixel| {
        let Some(glyph) = glyph_rect(x, y, width, height).filter(|_| pixel.a() != 0) else {
            return;
        };
        let (x, y, end_x, end_y) = (
            i64::from(glyph.x),
            i64::from(glyph.y),
            right_edge(glyph),
            bottom_edge(glyph),
        );
        measured = Some(measured.map_or((x, y, end_x, end_y), |(l, t, r, b)| {
            (l.min(x), t.min(y), r.max(end_x), b.max(end_y))
        }));
    });
    let Some(bounds) = measured.and_then(|(l, t, r, b)| from_edges(l, t, r, b)) else {
        return Ok(None);
    };
    let mut bitmap = pixmap(bounds.width, bounds.height)?;
    buffer.draw(fonts, cache, color, |x, y, width, height, pixel| {
        let Some(glyph) = glyph_rect(x, y, width, height).filter(|_| pixel.a() != 0) else {
            return;
        };
        let [r, g, b, a] = pixel.as_rgba();
        let mut paint = Paint::default();
        paint.set_color_rgba8(r, g, b, a);
        if let Some(rect) = tiny_skia::Rect::from_xywh(
            (glyph.x - bounds.x) as f32,
            (glyph.y - bounds.y) as f32,
            glyph.width as f32,
            glyph.height as f32,
        ) {
            bitmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
    });
    Ok(Some(Layer {
        bounds,
        pixmap: bitmap,
    }))
}

#[cfg(test)]
mod phase_m3_font_tests {
    use super::*;
    use nianova_ext_sdk::{ScreenFrame, ScreenMonitor, ScreenPoint, ScreenRect};

    fn sample_snapshot() -> ScreenSnapshot {
        let bounds = ScreenRect {
            x: 0,
            y: 0,
            width: 320,
            height: 80,
        };
        let pixels = [240u8, 240, 240, 255].repeat(320 * 80);
        ScreenSnapshot::new(
            vec![
                ScreenFrame::new(
                    ScreenMonitor {
                        id: 1,
                        bounds,
                        dpi: 96,
                    },
                    pixels,
                )
                .unwrap(),
            ],
            ScreenPoint { x: 0, y: 0 },
        )
        .unwrap()
    }

    fn sample_editor() -> Editor {
        let mut editor = Editor::new(ScreenRect {
            x: 0,
            y: 0,
            width: 320,
            height: 80,
        });
        editor.push(Annotation::Text {
            origin: ScreenPoint { x: 6, y: 8 },
            value: "中文标注 Hello M3 0123".into(),
            color: [210, 25, 35],
            font_size: 24,
        });
        editor.push(Annotation::Text {
            origin: ScreenPoint { x: 6, y: 42 },
            value: "Second line 文字".into(),
            color: [20, 90, 210],
            font_size: 18,
        });
        editor
    }

    #[test]
    fn m3_font_cache_release_cycles_produce_identical_pixels() {
        let _serial = super::fonts_test_guard();
        let snapshot = sample_snapshot();
        let editor = sample_editor();
        let plain_editor = Editor::new(ScreenRect {
            x: 0,
            y: 0,
            width: 320,
            height: 80,
        });
        let plain_png = compose_png(&snapshot, &plain_editor)
            .unwrap()
            .png_bytes
            .to_vec();

        let mut baseline_png: Option<Vec<u8>> = None;
        let mut baseline_layer_rgba: Option<Vec<u8>> = None;
        for round in 0..4 {
            release_font_cache();
            assert!(
                !fonts_cache_loaded(),
                "round {round}: cache must be cleared"
            );

            let png = compose_png(&snapshot, &editor).unwrap().png_bytes.to_vec();
            assert_ne!(
                png, plain_png,
                "round {round}: text annotations must render non-trivial pixels"
            );
            assert!(
                fonts_cache_loaded(),
                "round {round}: compose_png must populate font cache"
            );

            // Use the feature-independent layer renderer so default-feature tests also run.
            let mut preview = pixmap(320, 80).unwrap();
            paint_annotations(&snapshot, &editor, &mut preview).unwrap();
            let layer = AnnotationLayer {
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 320,
                    height: 80,
                },
                rgba: preview.take_demultiplied(),
            };

            if let Some(ref expected) = baseline_png {
                assert_eq!(
                    &png, expected,
                    "round {round}: PNG bytes changed after cache release"
                );
            } else {
                baseline_png = Some(png);
            }
            if let Some(ref expected) = baseline_layer_rgba {
                assert_eq!(
                    &layer.rgba, expected,
                    "round {round}: render_annotations pixels changed after cache release"
                );
            } else {
                baseline_layer_rgba = Some(layer.rgba);
            }
        }
        release_font_cache();
    }

    #[test]
    fn m3_concurrent_text_render_and_cache_release_is_safe() {
        let _serial = super::fonts_test_guard();
        let snapshot = sample_snapshot();
        let editor = sample_editor();
        let expected = compose_png(&snapshot, &editor).unwrap().png_bytes.to_vec();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let mut handles = Vec::new();
        for worker in 0..4 {
            let snap = snapshot.clone();
            let ed = editor.clone();
            let exp = expected.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..8 {
                    let out = compose_png(&snap, &ed).unwrap().png_bytes.to_vec();
                    assert_eq!(out, exp, "worker {worker} iter {i}: pixel output diverged");
                }
            }));
        }
        let releaser_snap = snapshot.clone();
        let releaser_ed = editor.clone();
        let rb = barrier.clone();
        handles.push(std::thread::spawn(move || {
            rb.wait();
            for _ in 0..10 {
                release_font_cache();
                let _ = compose_png(&releaser_snap, &releaser_ed).unwrap();
            }
        }));
        for h in handles {
            h.join().expect("font worker thread panicked or deadlocked");
        }
        release_font_cache();
    }

    #[test]
    fn m3_release_font_cache_idempotent_when_empty() {
        let _serial = super::fonts_test_guard();
        release_font_cache();
        assert!(!fonts_cache_loaded());
        release_font_cache();
        assert!(!fonts_cache_loaded());
    }
}
