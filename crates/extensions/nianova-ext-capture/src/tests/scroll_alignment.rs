use image::RgbaImage;
use nianova_ext_sdk::{CapturedRegionFrame, ScreenRect};

use super::{decode, rect};
use crate::stitch::{ScrollStitcher, StitchStep};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 312;
const LINE: u32 = 26;
const SIDEBAR: u32 = 112;
const FOOTER: u32 = 12;

fn bitmap(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RgbaImage {
    RgbaImage::from_fn(width, height, |x, y| image::Rgba(pixel(x, y)))
}

fn captured(image: RgbaImage) -> CapturedRegionFrame {
    CapturedRegionFrame::new(
        rect(-120, 32, image.width(), image.height()),
        image.into_raw(),
    )
    .unwrap()
}

fn editor_pixel(x: u32, y: u32) -> [u8; 4] {
    let (line, row) = (y / LINE, y % LINE);
    // Repeated code lines separated by whitespace, with distinct lines in each overlap.
    let text = match line {
        3 => "    render_footer();",
        7 => "    decode(input)?;",
        10 => "    commit(view);",
        13 => "    flush(cache);",
        17 => "    drop(guard);",
        _ => ["    value += 1;", "    continue;", ""][line as usize % 3],
    };
    let text_x = x.saturating_sub(SIDEBAR + 38);
    let letter = text.as_bytes().get((text_x / 8) as usize);
    if x >= SIDEBAR + 38
        && (6..16).contains(&row)
        && text_x % 8 < 6
        && let Some(&letter) = letter
    {
        let glyph = letter.rotate_left((row - 6) / 2);
        if letter != b' ' && glyph & (1 << (text_x % 8)) != 0 {
            return [200, 216, 232, 255];
        }
    }
    [30, 32, 34, 255]
}

fn editor_view(offset: u32) -> RgbaImage {
    bitmap(WIDTH, HEIGHT, |x, y| {
        if y == 0 {
            [78, 82, 92, 255]
        } else if y >= HEIGHT - FOOTER {
            [22, 80, 120, 255]
        } else if x < SIDEBAR {
            if (14..87).contains(&x) && (y + x / 7) % 23 < 7 {
                [118, 124, 130, 255]
            } else {
                [45, 49, 52, 255]
            }
        } else {
            editor_pixel(x, y - 1 + offset)
        }
    })
}

fn push(stitcher: &mut ScrollStitcher, pixels: &RgbaImage) -> StitchStep {
    stitcher.push_frame(&captured(pixels.clone())).unwrap()
}

fn assert_unique_editor_shift(before: &RgbaImage, after: &RgbaImage, expected: i32) {
    let body = rect(SIDEBAR as i32, 1, WIDTH - SIDEBAR, HEIGHT - FOOTER - 1);
    assert_unique_body_shift(before, after, body, expected);
}

fn assert_unique_body_shift(
    before: &RgbaImage,
    after: &RgbaImage,
    body: ScreenRect,
    expected: i32,
) {
    let content_rows = body.height as i32;
    let max_shift = content_rows - 96;
    let row = |y: i32| {
        let start = ((y + body.y) as usize * before.width() as usize + body.x as usize) * 4;
        start..start + body.width as usize * 4
    };
    let matches: Vec<_> = (-max_shift..=max_shift)
        .filter(|&dy| {
            let start = 0.max(-dy);
            let end = content_rows.min(content_rows - dy);
            (start..end).all(|y| before.as_raw()[row(y + dy)] == after.as_raw()[row(y)])
        })
        .collect();
    assert_eq!(matches, [expected], "clean editor overlap");
}

fn assert_appended(stitcher: &mut ScrollStitcher, view: &RgbaImage, added: u32, offset: u32) {
    assert_eq!(
        push(stitcher, view),
        StitchStep::Appended {
            added_rows: added,
            total_height: HEIGHT + offset,
        },
        "frame offset {offset}, expected to append {added} rows"
    );
    assert_eq!(stitcher.dimensions(), (WIDTH, HEIGHT + offset));
}

fn assert_pixels(actual: &RgbaImage, expected: &RgbaImage) {
    assert_eq!(actual.dimensions(), expected.dimensions());
    for (x, y, pixel) in actual.enumerate_pixels() {
        assert_eq!(pixel, expected.get_pixel(x, y), "pixel at ({x}, {y})");
    }
}

fn assert_output(stitcher: ScrollStitcher, expected: &RgbaImage) {
    let (width, height) = expected.dimensions();
    let (preview_width, preview_height, rgba) = stitcher.preview_tail_rgba(width, height).unwrap();
    assert_eq!((preview_width, preview_height), (width, height));
    assert_pixels(&RgbaImage::from_raw(width, height, rgba).unwrap(), expected);

    let png = stitcher.finish().unwrap();
    assert_eq!((png.width, png.height), (width, height));
    assert_pixels(&decode(&png.png_bytes), expected);
}

fn expected_editor(tails: &[(u32, u32)]) -> RgbaImage {
    let mut expected = editor_view(0);
    for &(offset, added) in tails {
        let view = editor_view(offset);
        let stride = WIDTH as usize * 4;
        let end = (HEIGHT - FOOTER) as usize * stride;
        let source = &view.as_raw()[end - added as usize * stride..end];
        let insertion = expected.as_raw().len() - FOOTER as usize * stride;
        let mut pixels = expected.into_raw();
        pixels.splice(insertion..insertion, source.iter().copied());
        expected = RgbaImage::from_raw(WIDTH, HEIGHT + offset, pixels).unwrap();
    }
    expected
}

#[test]
fn editor_small_steps_keep_fixed_edges_and_resume_past_the_tail() {
    let mut stitcher = ScrollStitcher::new();
    let first = editor_view(0);
    let second = editor_view(LINE);
    assert_unique_editor_shift(&first, &second, LINE as i32);
    assert_eq!(push(&mut stitcher, &first), StitchStep::Initial);
    assert_appended(&mut stitcher, &second, LINE, LINE);

    let mut with_popup = editor_view(2 * LINE);
    assert_unique_editor_shift(&second, &with_popup, LINE as i32);
    // The transient pixels are inside the overlap, including a distinct text line.
    for y in 125..143 {
        for x in 145..283 {
            with_popup.put_pixel(x, y, image::Rgba([84, 90, 112, 255]));
        }
    }
    assert_appended(&mut stitcher, &with_popup, LINE, 2 * LINE);
    assert_appended(&mut stitcher, &editor_view(3 * LINE), LINE, 3 * LINE);

    let preview = stitcher.preview_tail_rgba(WIDTH, HEIGHT + 3 * LINE);
    assert_eq!(
        push(&mut stitcher, &editor_view(LINE)),
        StitchStep::BackScrolled
    );
    assert_eq!(
        stitcher.preview_tail_rgba(WIDTH, HEIGHT + 3 * LINE),
        preview
    );
    let beyond_tail = 3 * LINE + 13;
    assert_appended(&mut stitcher, &editor_view(beyond_tail), 13, beyond_tail);
    assert_output(
        stitcher,
        &expected_editor(&[
            (LINE, LINE),
            (2 * LINE, LINE),
            (3 * LINE, LINE),
            (beyond_tail, 13),
        ]),
    );
}

#[test]
fn editor_large_step_preserves_a_single_copy_of_the_fixed_edges() {
    let mut stitcher = ScrollStitcher::new();
    let offset = 187;
    let before = editor_view(0);
    let after = editor_view(offset);
    assert_unique_editor_shift(&before, &after, offset as i32);
    assert_eq!(push(&mut stitcher, &before), StitchStep::Initial);
    assert_appended(&mut stitcher, &after, offset, offset);
    assert_output(stitcher, &expected_editor(&[(offset, offset)]));
}

fn pane_pixel(x: u32, y: u32) -> [u8; 4] {
    let seed = (y * 4099 + x).wrapping_mul(0x9e37_79b9);
    let [r, g, b, _] = (seed ^ (seed >> 16))
        .wrapping_mul(0x85eb_ca6b)
        .to_le_bytes();
    [r, g, b, 255]
}

#[test]
fn conflicting_scroll_columns_leave_png_and_preview_intact() {
    let (width, height) = (512, 160);
    let first = bitmap(width, height, pane_pixel);
    let split = bitmap(width, height, |x, y| {
        pane_pixel(x, y + if x < width / 2 { 26 } else { 49 })
    });
    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &first), StitchStep::Initial);
    assert_eq!(push(&mut stitcher, &split), StitchStep::MismatchTooFast);
    assert_output(stitcher, &first);
}

#[test]
fn a_thin_exact_overlap_is_insufficient_to_append() {
    let (width, height, overlap) = (512, 160, 8);
    let first = bitmap(width, height, pane_pixel);
    let after = bitmap(width, height, |x, y| pane_pixel(x, y + height - overlap));
    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &first), StitchStep::Initial);
    assert_eq!(push(&mut stitcher, &after), StitchStep::MismatchTooFast);
    assert_output(stitcher, &first);
}

#[test]
fn a_moving_editor_overlay_cannot_append_stationary_code() {
    let view = |top| {
        let mut view = editor_view(0);
        for y in top..top + 16 {
            for x in 430..510 {
                view.put_pixel(x, y, image::Rgba(pane_pixel(x, y - top)));
            }
        }
        view
    };
    let first = view(87);
    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &first), StitchStep::Initial);
    let step = push(&mut stitcher, &view(113));
    assert!(
        matches!(step, StitchStep::NoChange | StitchStep::MismatchTooFast),
        "stationary editor with only an overlay moving: {step:?}"
    );
    assert_output(stitcher, &first);
}

#[test]
fn chroma_shifted_scroll_appends_original_pixels_below_a_stationary_sidebar() {
    let (width, height, shift) = (640, 240, 67);
    let sidebar = 128;
    let view = |offset, tint| {
        bitmap(width, height, |x, y| {
            if x < sidebar {
                pane_pixel(x, y)
            } else {
                let [r, g, b, a] = pane_pixel(x, y + offset);
                [r % 255 + tint, g % 255 + tint, b % 255 + tint, a]
            }
        })
    };
    let before = view(0, 0);
    let after = view(shift, 1);
    // Every aligned content pixel differs, and the textured sidebar disagrees
    // with the same shift. Neither exact rows nor all-column overlap can align this pair.
    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &before), StitchStep::Initial);
    assert_eq!(
        push(&mut stitcher, &after),
        StitchStep::Appended {
            added_rows: shift,
            total_height: height + shift,
        }
    );
    let expected = bitmap(width, height + shift, |x, y| {
        if y < height {
            before.get_pixel(x, y).0
        } else {
            after.get_pixel(x, y - shift).0
        }
    });
    assert_output(stitcher, &expected);
}

#[test]
fn rewind_beyond_the_previous_viewport_matches_saved_rows() {
    let view = |offset| bitmap(WIDTH, HEIGHT, |x, y| pane_pixel(x, y + offset));
    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &view(0)), StitchStep::Initial);
    for offset in [120, 240, 360] {
        assert_appended(&mut stitcher, &view(offset), 120, offset);
    }

    let preview = stitcher.preview_tail_rgba(WIDTH, HEIGHT + 360);
    assert_eq!(push(&mut stitcher, &view(40)), StitchStep::BackScrolled);
    assert_eq!(stitcher.preview_tail_rgba(WIDTH, HEIGHT + 360), preview);
    assert_appended(&mut stitcher, &view(380), 20, 380);
    assert_output(stitcher, &bitmap(WIDTH, HEIGHT + 380, pane_pixel));
}

#[test]
fn cancelled_regional_match_does_not_commit_rows() {
    let before = editor_view(0);
    let after = editor_view(LINE);
    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &before), StitchStep::Initial);
    let mut guard_called = false;
    assert_eq!(
        stitcher
            .push_frame_guarded::<()>(&captured(after.clone()), || {
                guard_called = true;
                None
            })
            .unwrap(),
        None
    );
    assert!(guard_called);
    assert_eq!(stitcher.dimensions(), before.dimensions());
    let (width, height, rgba) = stitcher.preview_tail_rgba(WIDTH, HEIGHT).unwrap();
    assert_pixels(&RgbaImage::from_raw(width, height, rgba).unwrap(), &before);

    assert_appended(&mut stitcher, &after, LINE, LINE);
    assert_output(stitcher, &expected_editor(&[(LINE, LINE)]));
}

#[test]
fn sparse_line_numbers_disambiguate_repeated_editor_lines() {
    let (width, height, shift, gutter) = (400, 300, 26, 10);
    let view = |offset| {
        bitmap(width, height, |x, y| {
            // Most lines have the same strokes. Every fifth line has a short number
            // at the right, so a one-line alias has similar texture but different pixels.
            let (line, row) = ((y + offset) / 38, (y + offset) % 38);
            let stroke = (4..34).contains(&row) && x % 13 < 5 && (x / 13 + row / 3) % 7 < 6;
            let number = line % 5 == 1
                && (303..311).contains(&x)
                && (6..12).contains(&row)
                && ((line + 3) >> ((x - 303) % 5)) & 1 != 0;
            if y == 0 {
                [80, 100, 120, 255]
            } else if x < gutter {
                [44, 47, 50, 255]
            } else if stroke ^ number {
                [190, 200, 215, 255]
            } else {
                [30, 32, 34, 255]
            }
        })
    };
    let (before, after) = (view(0), view(shift));
    let body = rect(gutter as i32, 1, width - gutter, height - 1);
    assert_unique_body_shift(&before, &after, body, shift as i32);

    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &before), StitchStep::Initial);
    assert_eq!(
        push(&mut stitcher, &after),
        StitchStep::Appended {
            added_rows: shift,
            total_height: height + shift,
        }
    );
    let expected = bitmap(width, height + shift, |x, y| {
        if y < height {
            before.get_pixel(x, y).0
        } else {
            after.get_pixel(x, y - shift).0
        }
    });
    assert_output(stitcher, &expected);
}

fn assert_partial_repaint_is_rejected(refreshed_percent: u32) {
    let (width, height, shift) = (1000, 800, 84);
    // Keep the entire would-be append band stale, even at the 90% seam.
    let seam = (height * refreshed_percent / 100).min(height - shift);
    let view = |offset| bitmap(width, height, |x, y| pane_pixel(x, y + offset));
    let mut stitcher = ScrollStitcher::new();
    assert_eq!(push(&mut stitcher, &view(0)), StitchStep::Initial);
    let last = view(shift);
    assert_eq!(
        push(&mut stitcher, &last),
        StitchStep::Appended {
            added_rows: shift,
            total_height: height + shift,
        }
    );

    let complete = view(2 * shift);
    let partial = bitmap(width, height, |x, y| {
        if y < seam {
            complete.get_pixel(x, y).0
        } else {
            last.get_pixel(x, y).0
        }
    });
    let preview = stitcher.preview_tail_rgba(width, height + shift);
    let step = push(&mut stitcher, &partial);
    assert!(
        matches!(step, StitchStep::NoChange | StitchStep::MismatchTooFast),
        "rows 0..{seam} were refreshed; stale rows must not be appended: {step:?}"
    );
    assert_eq!(stitcher.dimensions(), (width, height + shift));
    assert!(stitcher.preview_tail_rgba(width, height + shift) == preview);

    assert_eq!(
        push(&mut stitcher, &complete),
        StitchStep::Appended {
            added_rows: shift,
            total_height: height + 2 * shift,
        },
        "complete frame after repaint through row {seam}"
    );
    assert_output(stitcher, &bitmap(width, height + 2 * shift, pane_pixel));
}

#[test]
fn partial_repaint_half_viewport_preserves_history() {
    assert_partial_repaint_is_rejected(50);
}

#[test]
fn partial_repaint_most_of_viewport_preserves_history() {
    assert_partial_repaint_is_rejected(90);
}
