//! Vertical stitching of physical sRGB capture regions.

use std::collections::HashMap;

use nianova_ext_sdk::{CapturedRegionFrame, MAX_CAPTURE_PIXELS, NianovaError, Result};
use rayon::prelude::*;

use crate::{CaptureImage, compose::encode_png};

mod regional;

const SIGNATURE_SAMPLES: usize = 24;
const ANCHOR_COUNT: usize = 8;
const CANDIDATE_COUNT: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StitchStep {
    Initial,
    Appended { added_rows: u32, total_height: u32 },
    NoChange,
    BackScrolled,
    MismatchTooFast,
    LimitReached { total_height: u32 },
}

pub struct ScrollStitcher {
    max_pixels: usize,
    last: Option<CapturedRegionFrame>,
    last_signatures: Option<Vec<RowSignature>>,
    // The prefix includes the first header and all accepted content. The
    // footer comes from the last accepted frame and can change independently.
    prefix: Vec<u8>,
    updated_footer: Vec<u8>,
    footer_revision: u64,
    fixed: Option<(usize, usize)>,
    total_height: usize,
}

impl Default for ScrollStitcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollStitcher {
    pub fn new() -> Self {
        Self::with_max_pixels(MAX_CAPTURE_PIXELS)
    }

    pub fn with_max_pixels(max_pixels: usize) -> Self {
        Self {
            max_pixels: max_pixels.min(MAX_CAPTURE_PIXELS),
            last: None,
            last_signatures: None,
            prefix: Vec::new(),
            updated_footer: Vec::new(),
            footer_revision: 0,
            fixed: None,
            total_height: 0,
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (
            self.last.as_ref().map_or(0, |frame| frame.bounds().width),
            self.total_height as u32,
        )
    }

    pub fn push_frame(&mut self, frame: &CapturedRegionFrame) -> Result<StitchStep> {
        Ok(self
            .push_frame_guarded(frame, || Some(()))?
            .expect("unguarded stitch"))
    }

    /// Match outside the caller's state lock. Retain the returned guard through any writes.
    pub(crate) fn push_frame_guarded<G>(
        &mut self,
        frame: &CapturedRegionFrame,
        commit: impl FnOnce() -> Option<G>,
    ) -> Result<Option<StitchStep>> {
        let rect = frame.bounds();
        let (width, height) = (rect.width as usize, rect.height as usize);
        let Some(last) = &self.last else {
            if width * height > self.max_pixels {
                return Ok(Some(StitchStep::LimitReached { total_height: 0 }));
            }
            let Some(_commit) = commit() else {
                return Ok(None);
            };
            self.total_height = height;
            self.last = Some(frame.clone());
            return Ok(Some(StitchStep::Initial));
        };
        if last.bounds() != rect {
            return Err(NianovaError::InvalidInput("长截图抓帧区域发生变化".into()));
        }

        let previous = FrameRows {
            rgba: last.rgba(),
            stride: width * 4,
            compare: (width - scrollbar_margin(width)) * 4,
        };
        let current = FrameRows {
            rgba: frame.rgba(),
            ..previous
        };
        let (mut top, mut bottom) = self.fixed.unwrap_or_default();
        let mut end = height - bottom;
        if similar(
            previous,
            current,
            top,
            top,
            end - top,
            Similarity::Unchanged,
        ) {
            let Some(_commit) = commit() else {
                return Ok(None);
            };
            if self.fixed.is_some() && bottom != 0 {
                let footer = &frame.rgba()[end * current.stride..];
                let anchor = &last.rgba()[end * previous.stride..];
                if footer != self.tail(last) {
                    if footer == anchor {
                        self.updated_footer.clear();
                    } else {
                        self.updated_footer
                            .try_reserve_exact(
                                footer.len().saturating_sub(self.updated_footer.len()),
                            )
                            .map_err(allocation_error)?;
                        self.updated_footer.clear();
                        self.updated_footer.extend_from_slice(footer);
                    }
                    self.footer_revision = self.footer_revision.wrapping_add(1);
                }
            }
            return Ok(Some(StitchStep::NoChange));
        }
        let previous_signatures = self
            .last_signatures
            .get_or_insert_with(|| signatures(previous, height));
        let current_signatures = signatures(current, height);
        let fast = |start, stop| {
            fast_displacement(
                previous,
                current,
                &previous_signatures[start..stop],
                &current_signatures[start..stop],
                start,
            )
        };
        let found = if let Some(dy) = fast(top, end).or_else(|| {
            if self.fixed.is_some() {
                return None;
            }
            let (header, footer) = fixed_rows(previous, current, height);
            let dy = (header != 0 || footer != 0)
                .then(|| fast(header, height - footer))
                .flatten()?;
            let (confirmed_top, confirmed_bottom) =
                regional::fixed_edges(previous, current, height, dy, u16::MAX);
            (confirmed_top >= header && confirmed_bottom >= footer).then_some(dy)
        }) {
            regional::Match::Shift(dy as isize, u16::MAX)
        } else {
            let rows = end - top;
            let exact_seed = || {
                let forward = unique_row_displacement(previous, current, top, rows);
                let backward = unique_row_displacement(current, previous, top, rows);
                match (forward, backward) {
                    (Some(dy), None) => Some(dy as isize),
                    (None, Some(dy)) => Some(-(dy as isize)),
                    _ => None,
                }
            };
            let prefix_rows = self.prefix.len() / previous.stride;
            let history = prefix_rows
                .saturating_sub(rows + top)
                .min(regional::HISTORY_ROWS);
            let reference = if history == 0 {
                previous.starting_at(top)
            } else {
                // Borrow the known tail. Its endpoint is the seam after which
                // net new rows may be committed, including after a rewind.
                FrameRows {
                    rgba: &self.prefix,
                    ..previous
                }
                .starting_at(prefix_rows - rows - history)
            };
            if rows > regional::MAX_REGIONAL_ROWS || previous.compare == 4 {
                // Keep the exact matcher available for heights outside the
                // regional budget and widths with too little horizontal texture.
                let cols = &previous_signatures[top..end];
                let next = &current_signatures[top..end];
                let dy = fast_displacement(current, previous, next, cols, top)
                    .map(|dy| -(dy as isize))
                    .or_else(|| {
                        exact_seed().filter(|&dy| {
                            let (a, b, shift) = if dy > 0 {
                                (previous, current, dy as usize)
                            } else {
                                (current, previous, dy.unsigned_abs())
                            };
                            exact_overlap(a, b, top, rows, shift)
                        })
                    });
                dy.map_or(regional::Match::Weak, |dy| {
                    regional::Match::Shift(dy, u16::MAX)
                })
            } else {
                regional::find(
                    reference,
                    previous.starting_at(top),
                    current.starting_at(top),
                    rows,
                    history,
                    exact_seed,
                )
            }
        };
        let (dy, moving) = match found {
            regional::Match::Shift(dy, moving) if dy > 0 => (dy as usize, moving),
            regional::Match::Shift(dy, _) if dy < 0 => return Ok(Some(StitchStep::BackScrolled)),
            _ => return Ok(Some(StitchStep::MismatchTooFast)),
        };
        if self.fixed.is_none() {
            (top, bottom) = regional::fixed_edges(previous, current, height, dy, moving);
            end = height - bottom;
            if end - top <= dy || end - top - dy < ((end - top) / 8).max(4) {
                return Ok(Some(StitchStep::MismatchTooFast));
            }
            // A long, textured suffix on the first move can masquerade as a
            // fixed footer when the compositor has only refreshed the top.
            if bottom >= 24.max(dy / 2)
                && regional::stale_tail(previous, current, top..height, dy, moving)
                && !regional::footer_separator(previous, end, moving)
            {
                return Ok(Some(StitchStep::MismatchTooFast));
            }
        }
        if regional::stale_tail(previous, current, top..end, dy, moving) {
            tracing::trace!(
                dy,
                end,
                "long capture append tail still at previous position"
            );
            return Ok(Some(StitchStep::MismatchTooFast));
        }

        let next_height = self.total_height + dy;
        if next_height > self.max_pixels / width {
            return Ok(Some(StitchStep::LimitReached {
                total_height: self.total_height as u32,
            }));
        }
        let stride = width * 4;
        let needed = next_height * stride;
        if self.prefix.capacity() < needed {
            let capacity = needed
                .max(self.prefix.capacity().saturating_mul(2))
                .min(self.max_pixels * 4);
            self.prefix
                .try_reserve_exact(capacity - self.prefix.len())
                .map_err(allocation_error)?;
        }
        let previous_len = self.prefix.len();
        if self.fixed.is_none() {
            self.prefix.extend_from_slice(&last.rgba()[..end * stride]);
        }
        self.prefix
            .extend_from_slice(&frame.rgba()[(end - dy) * stride..end * stride]);
        let Some(_commit) = commit() else {
            self.prefix.truncate(previous_len);
            return Ok(None);
        };
        // Anchor the detected edges on the first accepted move. Blank bands
        // passing the viewport edges later must not reclassify stitched rows.
        self.fixed = Some((top, bottom));
        self.updated_footer.clear();
        self.last = Some(frame.clone());
        self.last_signatures = Some(current_signatures);
        self.total_height = next_height;
        Ok(Some(StitchStep::Appended {
            added_rows: dy as u32,
            total_height: next_height as u32,
        }))
    }

    #[cfg(feature = "ui-gpui")]
    pub(crate) fn footer_revision(&self) -> u64 {
        self.footer_revision
    }

    pub fn preview_tail_rgba(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let (width, height) = self.dimensions();
        if width == 0 || max_width == 0 || max_height == 0 {
            return None;
        }
        let out_width = width.min(max_width);
        let source_height = ((u64::from(max_height) * u64::from(width)) / u64::from(out_width))
            .clamp(1, u64::from(height)) as u32;
        let out_height = scaled(source_height, out_width, width).min(max_height);
        self.preview(height - source_height, source_height, out_width, out_height)
    }

    #[cfg(feature = "ui-gpui")]
    pub(crate) fn preview_rgba(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let (width, height) = self.dimensions();
        if width == 0 || max_width == 0 || max_height == 0 {
            return None;
        }
        let mut out_width = width.min(max_width);
        let mut out_height = scaled(height, out_width, width);
        if out_height > max_height {
            out_width = scaled(out_width, max_height, out_height);
            out_height = max_height;
        }
        self.preview(0, height, out_width, out_height)
    }

    fn preview(
        &self,
        first: u32,
        rows: u32,
        out_width: u32,
        out_height: u32,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let last = self.last.as_ref()?;
        let width = last.bounds().width as usize;
        let stride = width * 4;
        let prefix_rows = self.prefix.len() / stride;
        let tail = self.tail(last);
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(out_width as usize * out_height as usize * 4)
            .ok()?;
        for y in 0..out_height {
            let source_y = first as usize + sample_coordinate(y, rows, out_height);
            let row = if source_y < prefix_rows {
                &self.prefix[source_y * stride..][..stride]
            } else {
                &tail[(source_y - prefix_rows) * stride..][..stride]
            };
            for x in 0..out_width {
                let offset = sample_coordinate(x, width as u32, out_width) * 4;
                rgba.extend_from_slice(&row[offset..offset + 4]);
            }
        }
        Some((out_width, out_height, rgba))
    }

    fn tail<'a>(&'a self, last: &'a CapturedRegionFrame) -> &'a [u8] {
        if !self.updated_footer.is_empty() {
            return &self.updated_footer;
        }
        let Some((_, bottom)) = self.fixed else {
            return last.rgba();
        };
        let start = (last.bounds().height as usize - bottom) * last.bounds().width as usize * 4;
        &last.rgba()[start..]
    }

    pub fn finish(mut self) -> Result<CaptureImage> {
        let (width, height) = self.dimensions();
        let last = self
            .last
            .take()
            .ok_or_else(|| NianovaError::InvalidInput("长截图没有有效画面".into()))?;
        if let Some((_, bottom)) = self.fixed {
            let footer_start = (last.bounds().height as usize - bottom) * width as usize * 4;
            let footer = if self.updated_footer.is_empty() {
                &last.rgba()[footer_start..]
            } else {
                self.updated_footer.as_slice()
            };
            self.prefix.extend_from_slice(footer);
            drop(last);
            drop(self.updated_footer);
            encode_png(width, height, &self.prefix)
        } else {
            encode_png(width, height, last.rgba())
        }
    }
}

/// Rows already committed to the prefix never change. Sample on a grid fixed at
/// its top and rebuild only when the next scale is needed to stay within the budget.
#[cfg(feature = "ui-gpui")]
#[derive(Default)]
pub(crate) struct ScrollThumbnail {
    row_step: usize,
    columns: Vec<usize>,
    prefix: Vec<u8>,
}

#[cfg(feature = "ui-gpui")]
impl ScrollThumbnail {
    pub(crate) fn update(&mut self, stitcher: &ScrollStitcher) -> Result<(u32, u32, Vec<u8>)> {
        const MAX_WIDTH: usize = 256;
        const MAX_ROWS: usize = 768;
        let (width, height) = stitcher.dimensions();
        let (width, height) = (width as usize, height as usize);
        let last = stitcher
            .last
            .as_ref()
            .ok_or_else(|| NianovaError::InvalidInput("长截图没有有效画面".into()))?;
        let stride = width * 4;
        let prefix_rows = stitcher.prefix.len() / stride;
        let row_step = width
            .div_ceil(MAX_WIDTH)
            .max(height.div_ceil(MAX_ROWS))
            .next_power_of_two();
        if self.row_step != row_step {
            self.row_step = row_step;
            self.prefix.clear();
            let out_width = width.div_ceil(row_step);
            self.columns = (0..out_width)
                .map(|x| sample_coordinate(x as u32, width as u32, out_width as u32) * 4)
                .collect();
        }
        let out_width = self.columns.len();
        let out_height = height.div_ceil(row_step);
        let out_stride = out_width * 4;
        let sample_row = |output: &mut Vec<u8>, source: &[u8]| {
            for &x in &self.columns {
                output.extend_from_slice(&source[x..x + 4]);
            }
        };
        let cached_rows = self.prefix.len() / out_stride;
        let next_rows = prefix_rows.div_ceil(row_step);
        self.prefix
            .try_reserve((next_rows - cached_rows) * out_stride)
            .map_err(allocation_error)?;
        for y in cached_rows..next_rows {
            let offset = y * row_step * stride;
            sample_row(&mut self.prefix, &stitcher.prefix[offset..offset + stride]);
        }

        let tail = stitcher.tail(last);
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(out_height * out_stride)
            .map_err(allocation_error)?;
        rgba.extend_from_slice(&self.prefix);
        for y in next_rows..out_height {
            let offset = (y * row_step - prefix_rows) * stride;
            sample_row(&mut rgba, &tail[offset..offset + stride]);
        }
        Ok((out_width as u32, out_height as u32, rgba))
    }
}

fn allocation_error(error: std::collections::TryReserveError) -> NianovaError {
    NianovaError::Platform(format!("无法分配长截图图像：{error}"))
}

fn scrollbar_margin(width: usize) -> usize {
    if width < 48 { 0 } else { (width / 12).min(24) }
}

fn scaled(value: u32, numerator: u32, denominator: u32) -> u32 {
    (u64::from(value) * u64::from(numerator) / u64::from(denominator)).max(1) as u32
}

fn sample_coordinate(index: u32, source: u32, output: u32) -> usize {
    (((2 * u64::from(index) + 1) * u64::from(source)) / (2 * u64::from(output))) as usize
}

#[derive(Clone, Copy)]
struct FrameRows<'a> {
    rgba: &'a [u8],
    stride: usize,
    compare: usize,
}

impl<'a> FrameRows<'a> {
    fn row(self, y: usize) -> &'a [u8] {
        &self.rgba[y * self.stride..][..self.compare]
    }

    fn starting_at(self, y: usize) -> Self {
        Self {
            rgba: &self.rgba[y * self.stride..],
            ..self
        }
    }

    fn columns(self, samples: &std::ops::Range<usize>) -> Self {
        let width = self.compare / 4;
        let left = (samples.start * width / SIGNATURE_SAMPLES) * 4;
        let right = (samples.end * width / SIGNATURE_SAMPLES) * 4;
        Self {
            rgba: &self.rgba[left..],
            compare: right - left,
            ..self
        }
    }
}

#[derive(Clone, Copy)]
enum Similarity {
    Unchanged,
    Static,
    Overlap,
}

fn similar(
    before: FrameRows,
    after: FrameRows,
    a: usize,
    b: usize,
    rows: usize,
    kind: Similarity,
) -> bool {
    let width = (before.compare / 4) as u64;
    let pixels = rows as u64 * width;
    let (max_difference, max_changed, pixel_tolerance, row_limit) = match kind {
        Similarity::Unchanged => (
            pixels * 9 / 2,
            (pixels / 8192).max(12),
            9,
            (width / 160).clamp(3, 12),
        ),
        Similarity::Static => (pixels * 9 / 2, pixels / 100, 9, width),
        Similarity::Overlap => (pixels * 12, pixels * 6 / 100, 18, (width / 32).clamp(6, 32)),
    };
    let (mut difference, mut changed, mut consecutive) = (0, 0, 0);
    for y in 0..rows {
        let left = before.row(a + y);
        let right = after.row(b + y);
        if left == right {
            consecutive = 0;
            continue;
        }
        let mut row_changed = 0;
        for (p, q) in left.as_chunks::<4>().0.iter().zip(right.as_chunks::<4>().0) {
            let delta = u64::from(p[0].abs_diff(q[0]))
                + u64::from(p[1].abs_diff(q[1]))
                + u64::from(p[2].abs_diff(q[2]));
            difference += delta;
            row_changed += u64::from(delta > pixel_tolerance);
        }
        changed += row_changed;
        // Small isolated changes are compatible with a stationary viewport.
        // A run of changed rows must survive dilution by surrounding blank space.
        consecutive = if row_changed >= 2 {
            consecutive + row_changed
        } else {
            0
        };
        if difference > max_difference
            || changed > max_changed
            || row_changed > row_limit
            || (matches!(kind, Similarity::Unchanged) && consecutive > 2 * row_limit)
        {
            return false;
        }
    }
    true
}

fn fixed_rows(before: FrameRows, after: FrameRows, height: usize) -> (usize, usize) {
    let fixed_edge = |from_bottom: bool| {
        let row_index = |offset| {
            if from_bottom {
                height - 1 - offset
            } else {
                offset
            }
        };
        let rows = (0..height / 3)
            .map(row_index)
            .take_while(|&y| similar(before, after, y, y, 1, Similarity::Static))
            .count();
        // A flat margin alone is ambiguous. Require visible structure
        // somewhere in the stationary band before treating it as fixed.
        let structured = (0..rows).map(row_index).any(|y| {
            let pixels = before.row(y).as_chunks::<4>().0;
            let background = &pixels[0];
            pixels
                .iter()
                .filter(|pixel| {
                    pixel[..3]
                        .iter()
                        .zip(&background[..3])
                        .any(|(&a, &b)| a.abs_diff(b) > 24)
                })
                .take(3)
                .count()
                >= 3
        });
        if structured { rows } else { 0 }
    };
    (fixed_edge(false), fixed_edge(true))
}

struct RowSignature {
    samples: [[u8; 2]; SIGNATURE_SAMPLES],
}

fn signatures(frame: FrameRows, height: usize) -> Vec<RowSignature> {
    let signature = |y| {
        let row = frame.row(y).as_chunks::<4>().0;
        // Interval extrema preserve strokes that fall between point samples.
        let samples = std::array::from_fn(|i| {
            let start = i * row.len() / SIGNATURE_SAMPLES;
            let end = ((i + 1) * row.len() / SIGNATURE_SAMPLES).max(start + 1);
            row[start..end]
                .iter()
                .fold([255_u8, 0_u8], |[low, high], p| {
                    let luma = ((77 * u32::from(p[0])
                        + 150 * u32::from(p[1])
                        + 29 * u32::from(p[2]))
                        >> 8) as u8;
                    [low.min(luma), high.max(luma)]
                })
        });
        RowSignature { samples }
    };
    if frame.compare * height >= 512 * 1024 {
        (0..height)
            .into_par_iter()
            .with_min_len(16)
            .map(signature)
            .collect()
    } else {
        (0..height).map(signature).collect()
    }
}

fn fast_displacement(
    before: FrameRows,
    after: FrameRows,
    previous: &[RowSignature],
    current: &[RowSignature],
    top: usize,
) -> Option<usize> {
    let cols = 0..SIGNATURE_SAMPLES;
    let ColumnMatch::Shift(dy) =
        match_columns(before, after, previous, current, top, cols.clone(), true)
    else {
        return None;
    };
    let band = current.len();
    let overlap = band - dy;
    let outliers = (overlap / 64).min(12);
    // The signature matcher already checked the full overlap. The fast path
    // also needs near-unanimous original rows, allowing isolated cursor pixels.
    if (0..overlap)
        .filter(|&y| before.row(top + y + dy) != after.row(top + y))
        .take(outliers + 1)
        .count()
        > outliers
    {
        return None;
    }
    // Probe reverse aliases using signatures before comparing any pixels.
    // Bound exact probes when blank samples leave too many plausible shifts.
    let min_overlap = (band / 8).max(4).min(band.div_ceil(2));
    let mut probes = 0;
    let mut evidence_row = None;
    for reverse in 1..=band - min_overlap {
        let overlap = band - reverse;
        if (0..8).all(|i| {
            let y = (2 * i + 1) * overlap / 16;
            sample_difference(&current[y + reverse], &previous[y], &cols) == 0
        }) && *evidence_row.get_or_insert_with(|| {
            (0..band)
                .filter(|&y| {
                    let row = &previous[y];
                    let textured = row.samples.iter().any(|p| p[1] - p[0] >= 8)
                        || sample_difference(row, &previous[y.saturating_sub(1)], &cols) >= 8;
                    textured
                        && sample_difference(row, &current[y], &cols) >= SIGNATURE_SAMPLES as u32
                })
                .nth(1)
                .unwrap_or(band)
        }) < overlap
        {
            probes += 1;
            if probes > 4 || exact_overlap(after, before, top, band, reverse) {
                return None;
            }
        }
    }
    Some(dy)
}

fn exact_overlap(
    a: FrameRows<'_>,
    b: FrameRows<'_>,
    top: usize,
    rows: usize,
    shift: usize,
) -> bool {
    (0..rows - shift).all(|y| a.row(top + y + shift) == b.row(top + y))
}

/// Recover a shift hidden by the coarse signature ranking. Exact, nonuniform rows
/// that occur once in each moving band provide independent evidence across the overlap.
fn unique_row_displacement(
    before: FrameRows,
    after: FrameRows,
    top: usize,
    band: usize,
) -> Option<usize> {
    let min_overlap = band.div_ceil(4).max(12);
    if band <= min_overlap {
        return None;
    }

    fn unique_rows<'a>(
        frame: &'a FrameRows<'_>,
        top: usize,
        band: usize,
    ) -> HashMap<&'a [u8], Option<usize>> {
        let mut rows = HashMap::new();
        for y in 0..band {
            let row = frame.row(top + y);
            let pixels = row.as_chunks::<4>().0;
            if pixels[1..].iter().all(|pixel| pixel == &pixels[0]) {
                continue;
            }
            rows.entry(row)
                .and_modify(|position| *position = None)
                .or_insert(Some(y));
        }
        rows
    }

    let previous = unique_rows(&before, top, band);
    let current = unique_rows(&after, top, band);
    let mut displacement = None;
    let mut evidence = [false; 3];
    for (row, y) in current {
        let (Some(y), Some(&Some(old_y))) = (y, previous.get(row)) else {
            continue;
        };
        if old_y == y {
            continue;
        }
        // A contradictory exact row (including backward motion) leaves the
        // displacement unresolved. Uniform and repeated rows cannot vote.
        let dy = old_y.checked_sub(y)?;
        let overlap = band - dy;
        if overlap < min_overlap || displacement.is_some_and(|prior| prior != dy) {
            return None;
        }
        displacement = Some(dy);
        evidence[y * evidence.len() / overlap] = true;
    }
    let dy = displacement?;
    let overlap = band - dy;
    if !evidence.into_iter().all(|supported| supported)
        || !similar(before, after, top + dy, top, overlap, Similarity::Overlap)
    {
        return None;
    }
    tracing::trace!(
        dy,
        overlap,
        "long capture displacement verified by unique rows"
    );
    Some(dy)
}

enum ColumnMatch {
    NoMatch,
    Ambiguous,
    Shift(usize),
}

fn match_columns(
    before: FrameRows,
    after: FrameRows,
    previous: &[RowSignature],
    current: &[RowSignature],
    top: usize,
    columns: std::ops::Range<usize>,
    moving: bool,
) -> ColumnMatch {
    let band = current.len();
    let min_overlap = (band / 8).max(4).min(band.div_ceil(2));
    if band <= min_overlap {
        return ColumnMatch::NoMatch;
    }
    // Search diverse anchor rows. The first partition is inside the minimum
    // overlap, so a short overlap can still vote for a candidate.
    let block = min_overlap.max(band.div_ceil(ANCHOR_COUNT));
    let anchors: Vec<_> = (0..band)
        .step_by(block)
        .filter_map(|start| {
            let information = |y: usize| {
                let above = y.saturating_sub(1);
                let below = (y + 1).min(band - 1);
                let samples = &current[y].samples[columns.clone()];
                let low = samples.iter().map(|pair| pair[0]).min().unwrap_or_default();
                let high = samples.iter().map(|pair| pair[1]).max().unwrap_or_default();
                let vertical = sample_difference(&current[y], &current[above], &columns)
                    .max(sample_difference(&current[y], &current[below], &columns))
                    / (2 * columns.len()) as u32;
                (high - low, vertical)
            };
            let end = if start == 0 {
                min_overlap
            } else {
                (start + block).min(band)
            };
            (start..end).max_by_key(|&y| information(y)).filter(|&y| {
                let (contrast, vertical) = information(y);
                contrast >= 8 || vertical >= 4
            })
        })
        .collect();
    if anchors.is_empty() {
        return ColumnMatch::NoMatch;
    }
    let mut candidates: Vec<(u32, std::cmp::Reverse<usize>, usize)> =
        Vec::with_capacity(CANDIDATE_COUNT + 1);
    for dy in 1..=band - min_overlap {
        let (mut hits, mut anchor_error, mut anchor_count) = (0, 0, 0);
        for &y in anchors.iter().take_while(|&&y| y + dy < band) {
            let difference = sample_difference(&previous[y + dy], &current[y], &columns);
            hits += usize::from(difference <= 16 * columns.len() as u32);
            anchor_error += difference;
            anchor_count += 1;
        }
        if hits == 0 {
            continue;
        }

        // Compare a sparse set of rows across the entire overlap before
        // running the full-width check on the highest-ranked shifts.
        let overlap = band - dy;
        let samples = overlap.min(16);
        let anchor_score = anchor_error / anchor_count;
        let cutoff = candidates
            .get(CANDIDATE_COUNT - 1)
            .map(|&(score, _, _)| score);
        let mut error = 0;
        for i in 0..samples {
            let y = (2 * i + 1) * overlap / (2 * samples);
            error += sample_difference(&previous[y + dy], &current[y], &columns);
            if cutoff.is_some_and(|score| anchor_score + error * 16 / samples as u32 > score) {
                break;
            }
        }
        let candidate = (
            anchor_score + error * 16 / samples as u32,
            std::cmp::Reverse(hits),
            dy,
        );
        let index = candidates.partition_point(|rank| *rank < candidate);
        if index < CANDIDATE_COUNT {
            candidates.insert(index, candidate);
            candidates.truncate(CANDIDATE_COUNT);
        }
    }
    let before = before.columns(&columns);
    let after = after.columns(&columns);
    // A matching blank band or stationary fixed column cannot establish motion.
    if candidates.is_empty()
        || !moving && similar(before, after, top, top, band, Similarity::Unchanged)
    {
        return ColumnMatch::NoMatch;
    }
    let verify = |dy| {
        let overlap = band - dy;
        // Require at least two aligned rows with evidence against zero displacement.
        let evidence = (0..overlap)
            .filter(|&y| {
                let stationary = sample_difference(&previous[y], &current[y], &columns);
                let threshold = 4 * columns.len() as u32;
                stationary >= threshold
                    && stationary - threshold
                        >= sample_difference(&previous[y + dy], &current[y], &columns)
            })
            .take(2)
            .count();
        evidence == 2 && similar(before, after, top + dy, top, overlap, Similarity::Overlap)
    };
    let mut candidates = candidates.into_iter();
    let Some((score, _, shift)) = candidates.find(|&(_, _, dy)| verify(dy)) else {
        return ColumnMatch::NoMatch;
    };
    // Equal or nearly equal verified shifts are typical of repeated rows or tiles.
    if candidates
        .take_while(|&(other, _, _)| other <= score + 8 * columns.len() as u32)
        .any(|(_, _, dy)| verify(dy))
    {
        return ColumnMatch::Ambiguous;
    }
    ColumnMatch::Shift(shift)
}

fn sample_difference(a: &RowSignature, b: &RowSignature, cols: &std::ops::Range<usize>) -> u32 {
    a.samples[cols.clone()]
        .iter()
        .zip(&b.samples[cols.clone()])
        .map(|(p, q)| u32::from(p[0].abs_diff(q[0])) + u32::from(p[1].abs_diff(q[1])))
        .sum()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use nianova_ext_sdk::ScreenRect;

    pub(crate) fn texture(x: u32, y: u32) -> [u8; 4] {
        let mut value = (y * 4099 + x).wrapping_mul(0x9e37_79b9);
        value = (value ^ (value >> 16)).wrapping_mul(0x85eb_ca6b);
        let [r, g, b, _] = value.to_le_bytes();
        [r, g, b, 255]
    }

    fn pixels(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        image::RgbaImage::from_fn(width, height, |x, y| image::Rgba(pixel(x, y))).into_raw()
    }

    pub(crate) fn frame(
        width: u32,
        height: u32,
        pixel: impl Fn(u32, u32) -> [u8; 4],
    ) -> CapturedRegionFrame {
        CapturedRegionFrame::new(
            ScreenRect {
                x: -120,
                y: 32,
                width,
                height,
            },
            pixels(width, height, pixel),
        )
        .unwrap()
    }

    fn append(stitcher: &mut ScrollStitcher, frame: &CapturedRegionFrame, rows: u32, total: u32) {
        assert_eq!(
            stitcher.push_frame(frame).unwrap(),
            StitchStep::Appended {
                added_rows: rows,
                total_height: total
            },
        );
        assert_eq!(stitcher.dimensions(), (frame.bounds().width, total));
    }

    fn assert_png(stitcher: ScrollStitcher, pixel: impl Fn(u32, u32) -> [u8; 4]) {
        let dimensions = stitcher.dimensions();
        let image = stitcher.finish().unwrap();
        assert_eq!((image.width, image.height), dimensions);
        let decoded =
            image::load_from_memory_with_format(&image.png_bytes, image::ImageFormat::Png)
                .unwrap()
                .into_rgba8();
        assert_eq!(decoded.dimensions(), dimensions);
        for (x, y, actual) in decoded.enumerate_pixels() {
            assert_eq!(actual.0, pixel(x, y), "pixel at ({x}, {y})");
        }
    }

    #[test]
    fn scrolling_only_one_quarter_does_not_append_stationary_document_rows() {
        let (width, height, shift) = (512, 128, 24);
        let mut stitcher = ScrollStitcher::new();
        assert_eq!(
            stitcher.push_frame(&frame(width, height, texture)).unwrap(),
            StitchStep::Initial
        );
        let ad_moves = frame(width, height, |x, y| {
            texture(x, if x < width / 4 { y + shift } else { y })
        });
        let step = stitcher.push_frame(&ad_moves).unwrap();
        assert!(
            matches!(step, StitchStep::NoChange | StitchStep::MismatchTooFast),
            "the three stationary quarters cannot be appended: {step:?}"
        );
        assert_eq!(stitcher.dimensions(), (width, height));
        assert_png(stitcher, texture);
    }

    #[test]
    fn scrolling_document_stitches_with_fixed_sidebar_and_dynamic_last_strip() {
        let (width, height) = (512, 128);
        let mut stitcher = ScrollStitcher::new();
        let viewport = |offset, phase| {
            frame(width, height, |x, y| match x {
                0..128 => texture(x, y),
                128..384 => texture(x, y + offset),
                _ => texture(x + phase, y * 3 + phase),
            })
        };
        assert_eq!(
            stitcher.push_frame(&viewport(0, 0)).unwrap(),
            StitchStep::Initial
        );
        append(&mut stitcher, &viewport(24, 333), 24, 152);
        append(&mut stitcher, &viewport(51, 777), 27, 179);
        assert_png(stitcher, |x, y| {
            let (offset, phase) = if y < 128 {
                (0, 0)
            } else if y < 152 {
                (24, 333)
            } else {
                (51, 777)
            };
            match x {
                0..128 => texture(x, y - offset),
                128..384 => texture(x, y),
                _ => texture(x + phase, (y - offset) * 3 + phase),
            }
        });
    }

    #[test]
    fn periodic_rows_without_a_unique_overlap_are_not_appended() {
        let (width, height) = (512, 128);
        let repeating_rows = |x, y| texture(x, y % 12);
        let mut stitcher = ScrollStitcher::new();
        assert_eq!(
            stitcher
                .push_frame(&frame(width, height, repeating_rows))
                .unwrap(),
            StitchStep::Initial
        );
        let shifted = frame(width, height, |x, y| repeating_rows(x, y + 5));
        let stride = width as usize * 4;
        let before = stitcher.last.as_ref().unwrap();
        let first = FrameRows {
            rgba: before.rgba(),
            stride,
            compare: stride,
        };
        let second = FrameRows {
            rgba: shifted.rgba(),
            ..first
        };
        assert_eq!(
            unique_row_displacement(first, second, 0, height as usize),
            None
        );
        assert_eq!(
            stitcher.push_frame(&shifted).unwrap(),
            StitchStep::MismatchTooFast
        );
        assert_eq!(stitcher.dimensions(), (width, height));
        assert_png(stitcher, repeating_rows);
    }

    #[test]
    #[ignore = "requires an external directory of controlled Monaco PNG pairs"]
    fn monaco_png_pairs_append_exactly_200_rows() {
        let root = std::path::PathBuf::from(
            std::env::var_os("NIANOVA_MONACO_TEST_DIR").expect("set NIANOVA_MONACO_TEST_DIR"),
        );
        for (width, height) in [(400, 300), (900, 750)] {
            let size = format!("{width}x{height}");
            let read = |phase| {
                let name = format!("code-{size}-{phase}.png");
                let png = image::open(root.join(&size).join(&name))
                    .unwrap_or_else(|err| panic!("could not decode {name}: {err}"))
                    .into_rgba8();
                assert_eq!(png.dimensions(), (width, height));
                png
            };
            let before = read("before");
            let after = read("after");
            let stride = width as usize * 4;
            let len = before.as_raw().len();
            let candidates: Vec<_> = (1..height as usize)
                .filter(|shift| {
                    let skip = shift * stride;
                    before.as_raw()[skip..] == after.as_raw()[..len - skip]
                })
                .collect();
            assert_eq!(candidates, [200], "unique exact overlap for {size}");

            let mut stitcher = ScrollStitcher::new();
            let first = frame(width, height, |x, y| before.get_pixel(x, y).0);
            let moved = frame(width, height, |x, y| after.get_pixel(x, y).0);
            assert_eq!(stitcher.push_frame(&first).unwrap(), StitchStep::Initial);
            append(&mut stitcher, &moved, 200, height + 200);
            assert_png(stitcher, |x, y| {
                if y < height {
                    before.get_pixel(x, y).0
                } else {
                    after.get_pixel(x, y - 200).0
                }
            });
            eprintln!(
                "{size}: appended 200 rows, overlap {}, PNG {width}x{}",
                height - 200,
                height + 200
            );
        }
    }

    #[test]
    fn exact_rows_recover_signature_collisions_and_resume_after_a_jump() {
        for (width, height) in [(400, 300), (900, 750)] {
            let compared = width as usize - scrollbar_margin(width as usize);
            // Pin each signature bin's luminance extrema while its interior varies by row.
            let anchors: HashMap<_, _> = (0..SIGNATURE_SAMPLES)
                .flat_map(|bin| {
                    let start = (bin * compared / SIGNATURE_SAMPLES) as u32;
                    [(start, [0, 0, 0, 255]), (start + 1, [255; 4])]
                })
                .collect();
            let document = |x, y| anchors.get(&x).copied().unwrap_or_else(|| texture(x, y));
            let at = |offset| frame(width, height, |x, y| document(x, offset + y));
            let first = at(0);
            let second = at(200);
            let before = FrameRows {
                rgba: first.rgba(),
                stride: width as usize * 4,
                compare: compared * 4,
            };
            let after = FrameRows {
                rgba: second.rgba(),
                ..before
            };
            assert!(matches!(
                match_columns(
                    before,
                    after,
                    &signatures(before, height as usize),
                    &signatures(after, height as usize),
                    0,
                    0..SIGNATURE_SAMPLES,
                    true
                ),
                ColumnMatch::NoMatch
            ));
            assert_eq!(
                unique_row_displacement(before, after, 0, height as usize),
                Some(200)
            );

            let mut stitcher = ScrollStitcher::new();
            assert_eq!(stitcher.push_frame(&first).unwrap(), StitchStep::Initial);
            append(&mut stitcher, &second, 200, height + 200);
            assert_eq!(
                stitcher.push_frame(&at(200 + height - 20)).unwrap(),
                StitchStep::MismatchTooFast
            );
            assert_eq!(stitcher.dimensions(), (width, height + 200));
            assert_eq!(stitcher.push_frame(&second).unwrap(), StitchStep::NoChange);
            append(&mut stitcher, &at(240), 40, height + 240);
            assert_png(stitcher, document);
        }
    }

    #[test]
    fn uniform_rows_cannot_supply_exact_overlap_evidence() {
        let (width, height) = (400, 300);
        let background = |_, y| [32 + (y % 180) as u8, 32, 32, 255];
        let before = frame(width, height, background);
        let after = frame(width, height, |x, y| background(x, y + 200));
        let first = FrameRows {
            rgba: before.rgba(),
            stride: width as usize * 4,
            compare: width as usize * 4,
        };
        let second = FrameRows {
            rgba: after.rgba(),
            ..first
        };
        assert_eq!(
            unique_row_displacement(first, second, 0, height as usize),
            None
        );

        let blank = frame(width, height, |_, _| [32, 32, 32, 255]);
        let mut stitcher = ScrollStitcher::new();
        assert_eq!(stitcher.push_frame(&blank).unwrap(), StitchStep::Initial);
        assert_eq!(stitcher.push_frame(&blank).unwrap(), StitchStep::NoChange);
        assert_eq!(stitcher.dimensions(), (width, height));
        assert_png(stitcher, |_, _| [32, 32, 32, 255]);
    }

    #[test]
    fn exact_row_votes_do_not_override_failed_overlap_verification() {
        let (width, height) = (400, 300);
        let before = frame(width, height, texture);
        let after = frame(width, height, |x, y| {
            if matches!(y, 8 | 42 | 78) {
                texture(x, y + 200)
            } else {
                texture(x, y + 1000)
            }
        });
        let stride = width as usize * 4;
        let first = FrameRows {
            rgba: before.rgba(),
            stride,
            compare: stride,
        };
        let second = FrameRows {
            rgba: after.rgba(),
            ..first
        };
        for (index, y) in [8, 42, 78].into_iter().enumerate() {
            assert_eq!(y * 3 / 100, index);
            assert_eq!(first.row(y + 200), second.row(y));
        }
        assert_eq!(
            unique_row_displacement(first, second, 0, height as usize),
            None
        );
        let mut stitcher = ScrollStitcher::new();
        assert_eq!(stitcher.push_frame(&before).unwrap(), StitchStep::Initial);
        assert_eq!(
            stitcher.push_frame(&after).unwrap(),
            StitchStep::MismatchTooFast
        );
        assert_eq!(stitcher.dimensions(), (width, height));
        assert_png(stitcher, texture);
    }

    #[test]
    #[ignore = "opt-in timing sample on synthetic 4K frames"]
    fn sample_4k_stitch_performance() {
        use std::time::Instant;

        let (width, height) = (3840, 2160);
        let mut stitcher = ScrollStitcher::new();
        assert_eq!(
            stitcher.push_frame(&frame(width, height, texture)).unwrap(),
            StitchStep::Initial
        );
        for index in 1..=5 {
            let offset = 240 * index;
            let viewport = frame(width, height, |x, y| texture(x, y + offset));
            let start = Instant::now();
            append(&mut stitcher, &viewport, 240, height + offset);
            eprintln!("4K append {index}: {:.2?}", start.elapsed());
        }
    }

    #[test]
    fn consecutive_shifts_preserve_every_png_row() {
        let mut stitcher = ScrollStitcher::new();
        let first = frame(96, 80, texture);
        assert_eq!(stitcher.push_frame(&first).unwrap(), StitchStep::Initial);
        assert_eq!(stitcher.dimensions(), (96, 80));
        for (offset, shift) in [(17, 17), (55, 38), (56, 1), (120, 64)] {
            append(
                &mut stitcher,
                &frame(96, 80, |x, y| texture(x, y + offset)),
                shift,
                80 + offset,
            );
        }
        assert_png(stitcher, texture);
    }

    #[test]
    fn sticky_edges_keep_first_header_and_latest_footer() {
        let mut stitcher = ScrollStitcher::new();
        let viewport = |offset, footer: u32| {
            frame(80, 80, |x, y| match y {
                0..=7 => texture(x, y + 500),
                74..=79 => texture(x, y + footer),
                _ => texture(x, y - 8 + offset),
            })
        };
        assert_eq!(
            stitcher.push_frame(&viewport(0, 700)).unwrap(),
            StitchStep::Initial
        );
        append(&mut stitcher, &viewport(20, 700), 20, 100);
        append(&mut stitcher, &viewport(43, 800), 23, 123);
        assert_eq!(
            stitcher.push_frame(&viewport(43, 900)).unwrap(),
            StitchStep::NoChange
        );
        assert_png(stitcher, |x, y| match y {
            0..=7 => texture(x, y + 500),
            117..=122 => texture(x, y - 43 + 900),
            _ => texture(x, y - 8),
        });
    }

    #[test]
    fn moving_scrollbar_is_ignored_for_static_and_scrolled_frames() {
        let mut stitcher = ScrollStitcher::new();
        let bar = |y, thumb| {
            if (thumb..thumb + 20).contains(&y) {
                [16, 16, 16, 255]
            } else {
                [240, 240, 240, 255]
            }
        };
        let viewport = |offset, thumb| {
            frame(96, 72, |x, y| {
                if x >= 88 {
                    bar(y, thumb)
                } else {
                    texture(x, y + offset)
                }
            })
        };
        assert_eq!(
            stitcher.push_frame(&viewport(0, 0)).unwrap(),
            StitchStep::Initial
        );
        assert_eq!(
            stitcher.push_frame(&viewport(0, 28)).unwrap(),
            StitchStep::NoChange
        );
        append(&mut stitcher, &viewport(21, 51), 21, 93);
        assert_png(stitcher, |x, y| {
            if x < 88 {
                texture(x, y)
            } else if y < 72 {
                bar(y, 0)
            } else {
                bar(y - 21, 51)
            }
        });
    }

    #[test]
    fn narrow_selection_uses_right_edge_as_content() {
        assert_eq!(scrollbar_margin(47), 0);
        for width in [1, 47] {
            let document = |x, y| {
                if x + 8 >= width {
                    texture(x, y)
                } else {
                    [255; 4]
                }
            };
            let mut stitcher = ScrollStitcher::new();
            assert_eq!(
                stitcher.push_frame(&frame(width, 64, document)).unwrap(),
                StitchStep::Initial
            );
            append(
                &mut stitcher,
                &frame(width, 64, |x, y| document(x, y + 19)),
                19,
                83,
            );
            assert_png(stitcher, document);
        }
    }

    #[test]
    fn sparse_texture_disambiguates_long_blank_bands() {
        let document = |x, y| match y {
            6..=9 | 60..=66 | 118..=122 | 171..=176 => texture(x, y),
            88..=145 => [210, 210, 210, 255],
            _ => [255; 4],
        };
        let mut stitcher = ScrollStitcher::new();
        assert_eq!(
            stitcher.push_frame(&frame(96, 115, document)).unwrap(),
            StitchStep::Initial
        );
        append(
            &mut stitcher,
            &frame(96, 115, |x, y| document(x, y + 37)),
            37,
            152,
        );
        append(
            &mut stitcher,
            &frame(96, 115, |x, y| document(x, y + 74)),
            37,
            189,
        );
        assert_png(stitcher, document);
    }

    #[test]
    fn sparse_text_movement_is_not_treated_as_stationary() {
        let document = |x, y| {
            let text_row = matches!(y, 129..=130 | 179..=180 | 259..=260);
            if text_row && (24..144).contains(&x) && (x + y) % 11 < 7 {
                [24, 24, 24, 255]
            } else {
                [255; 4]
            }
        };
        for width in [640, 1280] {
            let mut stitcher = ScrollStitcher::new();
            assert_eq!(
                stitcher.push_frame(&frame(width, 480, document)).unwrap(),
                StitchStep::Initial,
            );
            let scrolled = frame(width, 480, |x, y| document(x, y + 22));
            assert_eq!(
                stitcher.push_frame(&scrolled).unwrap(),
                StitchStep::Appended {
                    added_rows: 22,
                    total_height: 502,
                },
                "viewport width {width}",
            );
            assert_png(stitcher, document);
        }
    }

    #[test]
    fn rejected_steps_preserve_output_and_last_accepted_frame() {
        let mut stitcher = ScrollStitcher::with_max_pixels(64 * 90);
        let first = frame(64, 64, texture);
        let second = frame(64, 64, |x, y| texture(x, y + 18));
        assert_eq!(stitcher.push_frame(&first).unwrap(), StitchStep::Initial);
        append(&mut stitcher, &second, 18, 82);
        for (candidate, expected) in [
            (second.clone(), StitchStep::NoChange),
            (first.clone(), StitchStep::BackScrolled),
            (
                frame(64, 64, |x, y| texture(x, y + 200)),
                StitchStep::MismatchTooFast,
            ),
            (
                frame(64, 64, |x, y| texture(x, y + 35)),
                StitchStep::LimitReached { total_height: 82 },
            ),
        ] {
            let preview = stitcher.preview_tail_rgba(64, 82);
            assert_eq!(stitcher.push_frame(&candidate).unwrap(), expected);
            assert_eq!(stitcher.dimensions(), (64, 82));
            assert_eq!(stitcher.preview_tail_rgba(64, 82), preview);
            assert!(stitcher.prefix.capacity() <= 64 * 90 * 4);
        }
        assert!(matches!(
            stitcher.push_frame(&frame(63, 64, texture)),
            Err(NianovaError::InvalidInput(_))
        ));
        append(
            &mut stitcher,
            &frame(64, 64, |x, y| texture(x, y + 26)),
            8,
            90,
        );
        assert_png(stitcher, texture);

        let mut limited = ScrollStitcher::with_max_pixels(64 * 64 - 1);
        assert_eq!(
            limited.push_frame(&first).unwrap(),
            StitchStep::LimitReached { total_height: 0 }
        );
        assert_eq!(limited.dimensions(), (0, 0));
        assert_eq!(limited.prefix.capacity(), 0);
        assert!(matches!(
            limited.finish(),
            Err(NianovaError::InvalidInput(_))
        ));
    }

    #[test]
    fn tail_preview_is_bounded_and_samples_the_bottom_rows() {
        let mut stitcher = ScrollStitcher::new();
        assert!(stitcher.preview_tail_rgba(32, 12).is_none());
        assert_eq!(
            stitcher.push_frame(&frame(64, 60, texture)).unwrap(),
            StitchStep::Initial
        );
        append(
            &mut stitcher,
            &frame(64, 60, |x, y| texture(x, y + 24)),
            24,
            84,
        );
        assert!(stitcher.preview_tail_rgba(0, 12).is_none());
        assert!(stitcher.preview_tail_rgba(32, 0).is_none());
        let (width, height, rgba) = stitcher.preview_tail_rgba(32, 12).unwrap();
        assert_eq!((width, height), (32, 12));
        assert_eq!(
            rgba,
            pixels(width, height, |x, y| texture(2 * x + 1, 61 + 2 * y))
        );
    }

    #[cfg(feature = "ui-gpui")]
    #[test]
    fn thumbnail_rebuilds_at_height_boundary_and_preserves_the_full_document() {
        let mut stitcher = ScrollStitcher::new();
        let mut cache = ScrollThumbnail::default();
        assert!(cache.update(&stitcher).is_err());
        assert_eq!(
            stitcher.push_frame(&frame(64, 64, texture)).unwrap(),
            StitchStep::Initial
        );
        assert_eq!(
            cache.update(&stitcher).unwrap(),
            (64, 64, pixels(64, 64, texture))
        );
        for offset in (16..=736).step_by(16) {
            let height = 64 + offset;
            append(
                &mut stitcher,
                &frame(64, 64, |x, y| texture(x, y + offset)),
                16,
                height,
            );
            let expected = if height <= 768 {
                (64, height, pixels(64, height, texture))
            } else {
                (
                    32,
                    height / 2,
                    pixels(32, height / 2, |x, y| texture(x * 2 + 1, y * 2)),
                )
            };
            assert_eq!(
                cache.update(&stitcher).unwrap(),
                expected,
                "stitched height {height}"
            );
            assert_eq!(
                cache.update(&stitcher).unwrap(),
                expected,
                "unchanged height {height}"
            );
        }
        let (width, height, data) = stitcher.preview_rgba(64, 400).unwrap();
        assert_eq!((width, height), (32, 400));
        assert_eq!(
            data,
            pixels(width, height, |x, y| texture(x * 2 + 1, y * 2 + 1))
        );
        assert_png(stitcher, texture);
    }
}
