//! Generic PP-OCR (DBNet detection + CTC recognition) ONNX engine built on `ort` (`load-dynamic`).
//! The shared `onnxruntime.dll` is loaded lazily on first local inference only.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use image::imageops::FilterType;
use image::{RgbaImage, imageops};
use nianova_ext_sdk::{NianovaError, OcrImage, OcrLine, OcrRect, OcrResult, OcrWord, Result};
use ort::session::Session;
use ort::value::Tensor;
use parking_lot::Mutex;

use crate::config::{DetConfig, RecConfig, parse_det_config, parse_rec_config};

/// Longest image side fed to DBNet detection.
pub const DET_MAX_SIDE: u32 = 2048;
/// Alignment multiple required by DBNet backbone strides.
pub const DET_ALIGN_MULTIPLE: usize = 32;
/// Fixed recognition input height used by PP-OCRv6.
pub const REC_INPUT_HEIGHT: u32 = 48;
/// Recognition input width bounds after aspect-ratio resize.
pub const REC_MIN_WIDTH: u32 = 32;
pub const REC_MAX_WIDTH: u32 = 3200;
/// Filters empty / extremely low confidence recognition noise lines.
pub const MIN_REC_CONFIDENCE: f32 = 0.15;

/// White border added around the source image before DBNet detection so text touching screenshot
/// edges (e.g. a single tight line) is never clipped against the image boundary.
const DET_PAD_PX: u32 = 24;
/// Extra margin around each detected text box when cropping for recognition.
const REC_CROP_MARGIN_PX: u32 = 2;
/// Minimum recognition tensor width expected by PP-OCRv6 `RecResizeImg` (`[1, 3, 48, 160..3200]`).
const REC_MIN_PADDED_WIDTH: u32 = 160;

static ORT_ENV: OnceLock<ort::environment::Environment> = OnceLock::new();
static ORT_INIT_LOCK: Mutex<()> = Mutex::new(());

fn ort_err(err: impl std::fmt::Display) -> NianovaError {
    NianovaError::Platform(format!("ONNX Runtime 推理错误：{err}"))
}

/// Returns whether the shared `onnxruntime.dll` has already been initialized in this process.
/// Pure registry/disk queries never call `init_ort_runtime`.
pub fn ort_runtime_initialized() -> bool {
    ORT_ENV.get().is_some()
}

/// Loads and initializes the shared ONNX Runtime from `dll_path` once per process.
/// Subsequent calls are no-ops (safe across multiple models sharing one runtime).
pub fn init_ort_runtime(dll_path: &Path) -> Result<()> {
    if ORT_ENV.get().is_some() {
        return Ok(());
    }
    let _lock = ORT_INIT_LOCK.lock();
    if ORT_ENV.get().is_some() {
        return Ok(());
    }
    if !dll_path.is_file() {
        return Err(NianovaError::Platform(format!(
            "ONNX Runtime 动态库尚未下载或不存在：{}",
            dll_path.display()
        )));
    }

    #[cfg(windows)]
    let resolved_dll: PathBuf = fs::canonicalize(dll_path)
        .ok()
        .map(|p| strip_windows_verbatim_prefix(&p))
        .or_else(|| std::path::absolute(dll_path).ok())
        .unwrap_or_else(|| dll_path.to_path_buf());
    #[cfg(not(windows))]
    let resolved_dll: PathBuf = dll_path.to_path_buf();

    let builder = ort::init_from(&resolved_dll)
        .map_err(|e| NianovaError::Platform(format!("加载 onnxruntime.dll 失败：{e}")))?;
    let env = builder.with_name("nianova-ocr").build().map_err(ort_err)?;
    let _ = ORT_ENV.set(env);
    Ok(())
}

#[cfg(windows)]
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && !rest.starts_with("UNC\\")
    {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// In-memory DBNet + CTCLabelDecode sessions for one local PP-OCR model.
pub struct PpOcrSession {
    det: Session,
    rec: Session,
    det_cfg: DetConfig,
    rec_cfg: RecConfig,
    det_input_name: String,
    rec_input_name: String,
}

impl PpOcrSession {
    /// Loads `det` and `rec` ONNX sessions and their `inference.yml` configs from `model_dir`.
    pub fn load(model_dir: &Path, dll_path: &Path) -> Result<Self> {
        init_ort_runtime(dll_path)?;
        let env = ORT_ENV
            .get()
            .ok_or_else(|| NianovaError::Platform("ONNX Runtime 环境未初始化".into()))?;

        let det_yaml = fs::read_to_string(model_dir.join("det").join("inference.yml"))?;
        let rec_yaml = fs::read_to_string(model_dir.join("rec").join("inference.yml"))?;
        let det_cfg = parse_det_config(&det_yaml)?;
        let rec_cfg = parse_rec_config(&rec_yaml)?;
        if rec_cfg.character_dict.is_empty() {
            return Err(NianovaError::Platform(
                "rec/inference.yml 中缺少有效的 character_dict 字符字典".into(),
            ));
        }

        let parallelism = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let intra_threads = (parallelism / 2).clamp(1, 4);

        let mut det_builder = Session::builder(env)
            .map_err(ort_err)?
            .with_intra_threads(intra_threads)
            .map_err(ort_err)?
            .with_inter_threads(1)
            .map_err(ort_err)?;
        let det = det_builder
            .commit_from_file(model_dir.join("det").join("inference.onnx"))
            .map_err(ort_err)?;

        let mut rec_builder = Session::builder(env)
            .map_err(ort_err)?
            .with_intra_threads(intra_threads)
            .map_err(ort_err)?
            .with_inter_threads(1)
            .map_err(ort_err)?;
        let rec = rec_builder
            .commit_from_file(model_dir.join("rec").join("inference.onnx"))
            .map_err(ort_err)?;

        let det_input_name = det
            .inputs()
            .first()
            .map(|o| o.name().to_owned())
            .unwrap_or_else(|| "x".to_owned());
        let rec_input_name = rec
            .inputs()
            .first()
            .map(|o| o.name().to_owned())
            .unwrap_or_else(|| "x".to_owned());

        Ok(Self {
            det,
            rec,
            det_cfg,
            rec_cfg,
            det_input_name,
            rec_input_name,
        })
    }

    /// Runs detection + recognition on `image` and produces lines in source physical pixels.
    pub fn recognize(&mut self, image: &OcrImage, engine_id: &str) -> Result<OcrResult> {
        let started = Instant::now();
        if image.width == 0 || image.height == 0 {
            return Err(NianovaError::InvalidInput("OCR 图像尺寸必须非零".into()));
        }
        let expected_len = (image.width as usize)
            .checked_mul(image.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| NianovaError::InvalidInput("OCR 图像尺寸溢出".into()))?;
        if image.rgba.len() != expected_len {
            return Err(NianovaError::InvalidInput(
                "OCR 图像 RGBA 长度不匹配".into(),
            ));
        }

        let src_img = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
            .ok_or_else(|| NianovaError::InvalidInput("无法构造源图像缓冲区".into()))?;

        // --- Detection (with opaque white border padding to avoid edge-clipped text misses) ---
        let padded_w = image.width.saturating_add(DET_PAD_PX * 2);
        let padded_h = image.height.saturating_add(DET_PAD_PX * 2);
        let mut padded_img =
            RgbaImage::from_pixel(padded_w, padded_h, image::Rgba([255, 255, 255, 255]));
        imageops::overlay(
            &mut padded_img,
            &src_img,
            i64::from(DET_PAD_PX),
            i64::from(DET_PAD_PX),
        );

        let (det_data, det_w, det_h) = self.preprocess_det(&padded_img)?;
        let det_tensor = Tensor::<f32>::from_array((vec![1usize, 3, det_h, det_w], det_data))
            .map_err(ort_err)?;
        let det_outputs = self
            .det
            .run(ort::inputs![self.det_input_name.as_str() => det_tensor])
            .map_err(ort_err)?;
        let Some((_, det_first)) = det_outputs.iter().next() else {
            return Err(NianovaError::Platform("DBNet 模型未返回任何输出".into()));
        };
        let (shape, prob_data) = det_first.try_extract_tensor::<f32>().map_err(ort_err)?;
        let dims = &shape[..];
        if dims.len() < 2 {
            return Err(NianovaError::Platform(format!(
                "DBNet 输出形状异常：{dims:?}"
            )));
        }
        let map_h = dims[dims.len() - 2].max(0) as usize;
        let map_w = dims[dims.len() - 1].max(0) as usize;
        if map_w == 0 || map_h == 0 || prob_data.len() < map_w * map_h {
            return Err(NianovaError::Platform("DBNet 概率图数据不完整".into()));
        }
        let raw_boxes = postprocess_dbnet_heatmap(
            &prob_data[..map_w * map_h],
            map_w,
            map_h,
            padded_w,
            padded_h,
            &self.det_cfg,
        );
        drop(det_outputs);

        // Map boxes back from padded coordinates into the source image bounds.
        let pad_offset = DET_PAD_PX as f32;
        let boxes: Vec<OcrRect> = raw_boxes
            .into_iter()
            .filter_map(|r| {
                if !r.x.is_finite()
                    || !r.y.is_finite()
                    || !r.width.is_finite()
                    || !r.height.is_finite()
                {
                    return None;
                }
                let x0 = (r.x - pad_offset).clamp(0.0, image.width as f32);
                let y0 = (r.y - pad_offset).clamp(0.0, image.height as f32);
                let x1 = (r.x + r.width - pad_offset).clamp(0.0, image.width as f32);
                let y1 = (r.y + r.height - pad_offset).clamp(0.0, image.height as f32);
                let w = x1 - x0;
                let h = y1 - y0;
                if w <= 1.0 || h <= 1.0 {
                    return None;
                }
                Some(OcrRect {
                    x: x0,
                    y: y0,
                    width: w,
                    height: h,
                })
            })
            .collect();

        // --- Recognition ---
        let mut lines = Vec::new();
        for rect in boxes {
            let margin = REC_CROP_MARGIN_PX as f32;
            let expanded = OcrRect {
                x: rect.x - margin,
                y: rect.y - margin,
                width: rect.width + margin * 2.0,
                height: rect.height + margin * 2.0,
            };
            let Some((x, y, w, h)) = clamp_crop_rect(&expanded, image.width, image.height) else {
                continue;
            };
            let crop = imageops::crop_imm(&src_img, x, y, w, h).to_image();
            // Rotate narrow vertical text columns 90° counter-clockwise so CJK lines read left-to-right.
            let oriented = if (h as f32) > (w as f32) * 1.5 && w < 64 {
                imageops::rotate270(&crop)
            } else {
                crop
            };
            let (ow, oh) = oriented.dimensions();
            let target_h = REC_INPUT_HEIGHT;
            let resized_w = ((target_h as f32 * ow as f32 / oh.max(1) as f32).ceil() as u32)
                .clamp(1, REC_MAX_WIDTH);
            let padded_w = resized_w
                .max(REC_MIN_PADDED_WIDTH)
                .div_ceil(8)
                .min(REC_MAX_WIDTH / 8)
                * 8;
            let resized = imageops::resize(&oriented, resized_w, target_h, FilterType::Triangle);
            let rec_data = build_chw_bgr_zero_padded(&resized, padded_w);
            let rec_tensor = Tensor::<f32>::from_array((
                vec![1usize, 3, target_h as usize, padded_w as usize],
                rec_data,
            ))
            .map_err(ort_err)?;
            let rec_outputs = self
                .rec
                .run(ort::inputs![self.rec_input_name.as_str() => rec_tensor])
                .map_err(ort_err)?;
            let Some((_, rec_first)) = rec_outputs.iter().next() else {
                continue;
            };
            let (rec_shape, logits) = rec_first.try_extract_tensor::<f32>().map_err(ort_err)?;
            let rec_dims = &rec_shape[..];
            if rec_dims.len() < 2 {
                continue;
            }
            let seq_len = rec_dims[rec_dims.len() - 2].max(0) as usize;
            let num_classes = rec_dims[rec_dims.len() - 1].max(0) as usize;
            if seq_len == 0 || num_classes == 0 || logits.len() < seq_len * num_classes {
                continue;
            }
            let probs =
                ensure_ctc_probabilities(&logits[..seq_len * num_classes], seq_len, num_classes);
            let (text, score) = ctc_greedy_decode(
                probs.as_ref(),
                seq_len,
                num_classes,
                &self.rec_cfg.character_dict,
            );
            let clean = text.trim();
            if clean.is_empty() || score < MIN_REC_CONFIDENCE {
                continue;
            }
            let words = build_words(clean, &rect);
            lines.push(OcrLine {
                text: clean.to_owned(),
                bounds: rect,
                words,
            });
        }

        let text = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        Ok(OcrResult {
            engine_id: engine_id.to_owned(),
            language: None,
            text,
            lines,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    fn preprocess_det(&self, src: &RgbaImage) -> Result<(Vec<f32>, usize, usize)> {
        let (w, h) = src.dimensions();
        let max_side = w.max(h) as f32;
        let scale = if max_side > DET_MAX_SIDE as f32 {
            DET_MAX_SIDE as f32 / max_side
        } else {
            1.0
        };
        let scaled_w = ((w as f32 * scale).round() as usize).max(1);
        let scaled_h = ((h as f32 * scale).round() as usize).max(1);
        let align = DET_ALIGN_MULTIPLE;
        let det_w = scaled_w.div_ceil(align).max(1) * align;
        let det_h = scaled_h.div_ceil(align).max(1) * align;
        let resized = imageops::resize(src, det_w as u32, det_h as u32, FilterType::Triangle);
        let data = build_chw_bgr(&resized, self.det_cfg.mean, self.det_cfg.std);
        Ok((data, det_w, det_h))
    }
}

fn clamp_crop_rect(rect: &OcrRect, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.width.is_finite()
        || !rect.height.is_finite()
    {
        return None;
    }
    if width == 0 || height == 0 {
        return None;
    }
    let x0 = rect.x.floor().clamp(0.0, (width - 1) as f32) as u32;
    let y0 = rect.y.floor().clamp(0.0, (height - 1) as f32) as u32;
    let x1 = (rect.x + rect.width).ceil().clamp(0.0, width as f32) as u32;
    let y1 = (rect.y + rect.height).ceil().clamp(0.0, height as f32) as u32;
    let w = x1.saturating_sub(x0).max(1).min(width - x0);
    let h = y1.saturating_sub(y0).max(1).min(height - y0);
    Some((x0, y0, w, h))
}

fn build_chw_bgr(img: &RgbaImage, mean: [f32; 3], std: [f32; 3]) -> Vec<f32> {
    let (w, h) = img.dimensions();
    let plane = (w * h) as usize;
    let mut out = vec![0f32; plane * 3];
    let std_safe = [
        if std[0].abs() < 1e-8 { 1.0 } else { std[0] },
        if std[1].abs() < 1e-8 { 1.0 } else { std[1] },
        if std[2].abs() < 1e-8 { 1.0 } else { std[2] },
    ];
    for (i, px) in img.pixels().enumerate() {
        let [r, g, b, _] = px.0;
        let bgr = [b as f32 / 255.0, g as f32 / 255.0, r as f32 / 255.0];
        for c in 0..3 {
            out[c * plane + i] = (bgr[c] - mean[c]) / std_safe[c];
        }
    }
    out
}

/// Builds the CHW BGR tensor normalized by `(v / 255 - 0.5) / 0.5` at `(w, 48)` and right-pads
/// each row/channel plane with `0.0` out to `padded_w` (`RecResizeImg` zero-padding semantics).
fn build_chw_bgr_zero_padded(img: &RgbaImage, padded_w: u32) -> Vec<f32> {
    let (w, h) = img.dimensions();
    let padded_w = padded_w.max(w);
    let dst_plane = (padded_w * h) as usize;
    let src_plane = (w * h) as usize;
    let src = build_chw_bgr(img, [0.5, 0.5, 0.5], [0.5, 0.5, 0.5]);
    let mut out = vec![0f32; dst_plane * 3];
    for c in 0..3 {
        for row in 0..h as usize {
            let dst_start = c * dst_plane + row * padded_w as usize;
            let src_start = c * src_plane + row * w as usize;
            out[dst_start..dst_start + w as usize]
                .copy_from_slice(&src[src_start..src_start + w as usize]);
        }
    }
    out
}

/// Accepts either softmax probabilities or raw model logits. When the first timestep is outside
/// `[0, 1]` or its sum is not ~1.0, applies numerically stable per-timestep softmax.
fn ensure_ctc_probabilities<'a>(
    data: &'a [f32],
    seq_len: usize,
    num_classes: usize,
) -> Cow<'a, [f32]> {
    if seq_len == 0 || num_classes == 0 || data.len() < seq_len * num_classes {
        return Cow::Borrowed(data);
    }
    let first = &data[..num_classes];
    let sum: f32 = first.iter().sum();
    let out_of_range = first
        .iter()
        .any(|&v| !v.is_finite() || v < -1e-3 || v > 1.001);
    if !out_of_range && (0.95..=1.05).contains(&sum) {
        return Cow::Borrowed(data);
    }

    let mut out = vec![0f32; seq_len * num_classes];
    for t in 0..seq_len {
        let src = &data[t * num_classes..(t + 1) * num_classes];
        let dst = &mut out[t * num_classes..(t + 1) * num_classes];
        let max_logit = src.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut exp_sum = 0.0f32;
        for (i, &v) in src.iter().enumerate() {
            let e = if v.is_finite() && max_logit.is_finite() {
                (v - max_logit).exp()
            } else {
                0.0
            };
            dst[i] = e;
            exp_sum += e;
        }
        if exp_sum.is_finite() && exp_sum > 0.0 {
            for v in dst.iter_mut() {
                *v /= exp_sum;
            }
        } else {
            dst.fill(1.0 / num_classes as f32);
        }
    }
    Cow::Owned(out)
}

fn build_words(text: &str, bounds: &OcrRect) -> Vec<OcrWord> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() <= 1 {
        return vec![OcrWord {
            text: text.to_owned(),
            bounds: bounds.clone(),
        }];
    }
    let total_chars: usize = tokens.iter().map(|t| t.chars().count().max(1)).sum();
    let mut cursor_x = bounds.x;
    let mut words = Vec::with_capacity(tokens.len());
    for (idx, token) in tokens.iter().enumerate() {
        let frac = token.chars().count().max(1) as f32 / total_chars.max(1) as f32;
        let w = if idx + 1 == tokens.len() {
            (bounds.x + bounds.width - cursor_x).max(1.0)
        } else {
            bounds.width * frac
        };
        words.push(OcrWord {
            text: (*token).to_owned(),
            bounds: OcrRect {
                x: cursor_x,
                y: bounds.y,
                width: w,
                height: bounds.height,
            },
        });
        cursor_x += w;
    }
    words
}

/// Postprocesses a DBNet probability heatmap (`[map_height, map_width]` row-major probabilities in `0..=1`):
/// binarize by `thresh` -> 8-connected components -> mean score `>= box_thresh` -> bounding-rect area/perimeter
/// `unclip_ratio` expansion (`distance = area * unclip_ratio / perimeter`) -> mapped to original physical pixels
/// and sorted in reading order (top-to-bottom, left-to-right within a line), capped at `max_candidates`.
pub fn postprocess_dbnet_heatmap(
    prob: &[f32],
    map_width: usize,
    map_height: usize,
    orig_width: u32,
    orig_height: u32,
    cfg: &DetConfig,
) -> Vec<OcrRect> {
    if map_width == 0 || map_height == 0 || orig_width == 0 || orig_height == 0 {
        return Vec::new();
    }
    let total = map_width.saturating_mul(map_height);
    if prob.len() < total {
        return Vec::new();
    }

    let mut visited = vec![false; total];
    let mut candidates: Vec<(OcrRect, f32)> = Vec::new();

    const NEIGHBORS: [(isize, isize); 8] = [
        (-1, -1),
        (0, -1),
        (1, -1),
        (-1, 0),
        (1, 0),
        (-1, 1),
        (0, 1),
        (1, 1),
    ];

    for start in 0..total {
        // Preserve `!(prob >= thresh)` semantics for NaN (incomparable => skip).
        if visited[start]
            || !matches!(
                prob[start].partial_cmp(&cfg.thresh),
                Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
            )
        {
            continue;
        }
        visited[start] = true;
        let mut queue = VecDeque::new();
        queue.push_back(start);

        let mut min_x = start % map_width;
        let mut max_x = min_x;
        let mut min_y = start / map_width;
        let mut max_y = min_y;
        let mut sum_score = 0.0f32;
        let mut count = 0usize;

        while let Some(idx) = queue.pop_front() {
            let x = idx % map_width;
            let y = idx / map_width;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            sum_score += prob[idx].max(0.0);
            count += 1;

            for (dx, dy) in NEIGHBORS {
                let nx = x as isize + dx;
                let ny = y as isize + dy;
                if nx < 0 || ny < 0 || nx >= map_width as isize || ny >= map_height as isize {
                    continue;
                }
                let nidx = ny as usize * map_width + nx as usize;
                if !visited[nidx] && prob[nidx] >= cfg.thresh {
                    visited[nidx] = true;
                    queue.push_back(nidx);
                }
            }
        }

        let mean_score = if count > 0 {
            sum_score / count as f32
        } else {
            0.0
        };
        if mean_score < cfg.box_thresh || count == 0 {
            continue;
        }

        let rect_w = (max_x - min_x + 1) as f32;
        let rect_h = (max_y - min_y + 1) as f32;
        let area = rect_w * rect_h;
        let perimeter = 2.0 * (rect_w + rect_h);
        let distance = (area * cfg.unclip_ratio) / perimeter.max(1.0);

        let x0 = (min_x as f32 - distance).max(0.0);
        let y0 = (min_y as f32 - distance).max(0.0);
        let x1 = (max_x as f32 + 1.0 + distance).min(map_width as f32);
        let y1 = (max_y as f32 + 1.0 + distance).min(map_height as f32);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }

        let sx = orig_width as f32 / map_width as f32;
        let sy = orig_height as f32 / map_height as f32;
        let ox0 = (x0 * sx).clamp(0.0, orig_width as f32);
        let oy0 = (y0 * sy).clamp(0.0, orig_height as f32);
        let ox1 = (x1 * sx).clamp(0.0, orig_width as f32);
        let oy1 = (y1 * sy).clamp(0.0, orig_height as f32);
        let out_rect = OcrRect {
            x: ox0,
            y: oy0,
            width: (ox1 - ox0).max(0.0),
            height: (oy1 - oy0).max(0.0),
        };
        if out_rect.width > 0.0 && out_rect.height > 0.0 {
            candidates.push((out_rect, mean_score));
        }
    }

    let limit = cfg.max_candidates;
    if candidates.len() > limit {
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        candidates.truncate(limit);
    }

    let mut rects: Vec<OcrRect> = candidates.into_iter().map(|(r, _)| r).collect();
    rects.sort_by(|a, b| {
        let line_tol = (a.height.min(b.height) * 0.5).max(1.0);
        if (a.y - b.y).abs() > line_tol {
            a.y.total_cmp(&b.y)
        } else {
            a.x.total_cmp(&b.x)
        }
    });
    rects
}

/// Standard PaddleOCR greedy CTC decode:
/// index `0` is blank, adjacent duplicate indices are merged (`blank` resets repetition),
/// `1..=dict.len()` maps to `dict[idx - 1]`, and when `num_classes > dict.len() + 1` index
/// `dict.len() + 1` maps to a space `" "`. Returns `(decoded_text, mean_token_confidence)`.
pub fn ctc_greedy_decode(
    logits: &[f32],
    seq_len: usize,
    num_classes: usize,
    dict: &[String],
) -> (String, f32) {
    if seq_len == 0 || num_classes == 0 {
        return (String::new(), 0.0);
    }
    let mut out = String::new();
    let mut prev_idx = usize::MAX;
    let mut score_sum = 0.0f32;
    let mut score_count = 0usize;

    for t in 0..seq_len {
        let Some(offset) = t.checked_mul(num_classes) else {
            break;
        };
        if offset.saturating_add(num_classes) > logits.len() {
            break;
        }
        let slice = &logits[offset..offset + num_classes];
        let mut best_idx = 0usize;
        let mut best_val = slice[0];
        for (idx, &val) in slice.iter().enumerate().skip(1) {
            if val.total_cmp(&best_val).is_gt() {
                best_val = val;
                best_idx = idx;
            }
        }

        if best_idx != 0 && best_idx != prev_idx {
            let piece: Option<&str> = if best_idx <= dict.len() {
                Some(dict[best_idx - 1].as_str())
            } else if num_classes > dict.len() + 1 && best_idx == dict.len() + 1 {
                Some(" ")
            } else {
                None
            };
            if let Some(piece) = piece {
                out.push_str(piece);
                score_sum += if best_val.is_finite() {
                    best_val.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                score_count += 1;
            }
        }
        prev_idx = best_idx;
    }

    let mean_score = if score_count > 0 {
        score_sum / score_count as f32
    } else {
        0.0
    };
    (out, mean_score)
}
