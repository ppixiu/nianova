//! Pure-function tests for DBNet heatmap postprocessing and CTC greedy decoding.

use nianova_ocr::{DetConfig, ctc_greedy_decode, postprocess_dbnet_heatmap};

fn det_cfg(thresh: f32, box_thresh: f32, unclip_ratio: f32, max_candidates: usize) -> DetConfig {
    DetConfig {
        thresh,
        box_thresh,
        unclip_ratio,
        max_candidates,
        ..DetConfig::default()
    }
}

fn set_px(prob: &mut [f32], w: usize, x: usize, y: usize, val: f32) {
    prob[y * w + x] = val;
}

#[test]
fn dbnet_empty_and_invalid_shapes_return_empty() {
    let cfg = DetConfig::default();
    let zeros = vec![0.0f32; 16 * 16];
    assert!(postprocess_dbnet_heatmap(&zeros, 16, 16, 160, 160, &cfg).is_empty());
    assert!(postprocess_dbnet_heatmap(&zeros, 0, 16, 160, 160, &cfg).is_empty());
    assert!(postprocess_dbnet_heatmap(&zeros, 16, 0, 160, 160, &cfg).is_empty());
    assert!(postprocess_dbnet_heatmap(&zeros, 16, 16, 0, 160, &cfg).is_empty());
    assert!(postprocess_dbnet_heatmap(&zeros, 16, 16, 160, 0, &cfg).is_empty());
    // Buffer shorter than map_width * map_height must not panic.
    assert!(postprocess_dbnet_heatmap(&zeros[..10], 16, 16, 160, 160, &cfg).is_empty());
}

#[test]
fn dbnet_pixel_threshold_and_mean_box_threshold() {
    let cfg = det_cfg(0.3, 0.5, 0.4, 3000);
    let (w, h) = (30, 10);
    let mut prob = vec![0.0f32; w * h];

    // Cluster A: 0.29 pixels (< thresh 0.3) must be ignored.
    for x in 1..3 {
        for y in 1..3 {
            set_px(&mut prob, w, x, y, 0.29);
        }
    }

    // Cluster B: all pixels >= thresh, max is 0.90, but mean = (0.9+0.32*3)/4 = 0.465 < box_thresh 0.5.
    let (bx, by) = (10, 2);
    set_px(&mut prob, w, bx, by, 0.90);
    set_px(&mut prob, w, bx + 1, by, 0.32);
    set_px(&mut prob, w, bx, by + 1, 0.32);
    set_px(&mut prob, w, bx + 1, by + 1, 0.32);

    // Cluster C: mean >= 0.5 -> survives (single strong component).
    for x in 20..24 {
        for y in 2..4 {
            set_px(&mut prob, w, x, y, 0.85);
        }
    }

    let boxes = postprocess_dbnet_heatmap(&prob, w, h, 300, 100, &cfg);
    assert_eq!(boxes.len(), 1, "only cluster C should survive: {boxes:?}");
    let b = &boxes[0];
    // Cluster C starts around x=20/30 * 300 = 200 (minus small unclip padding).
    assert!(b.x < 200.0 && b.x > 150.0, "unexpected x: {}", b.x);
    assert!(b.width > 20.0);
}

#[test]
fn dbnet_uses_eight_connected_components() {
    // Diagonal pixels touch only at corners; 8-connectivity merges them into one component.
    let cfg = det_cfg(0.2, 0.3, 0.2, 100);
    let (w, h) = (20, 20);
    let mut prob = vec![0.0f32; w * h];
    for i in 0..3 {
        set_px(&mut prob, w, 2 + i, 2 + i, 0.9);
    }
    let boxes = postprocess_dbnet_heatmap(&prob, w, h, 200, 200, &cfg);
    assert_eq!(
        boxes.len(),
        1,
        "diagonal pixels must form one 8-connected box"
    );
    // Bounding box spans roughly x,y in [2..5]/20*200 = [20..50] plus unclip padding.
    let b = &boxes[0];
    assert!(b.x < 20.0 && b.x > 0.0);
    assert!(b.x + b.width > 50.0);

    // Two separated diagonal groups -> two boxes.
    for i in 0..3 {
        set_px(&mut prob, w, 12 + i, 12 + i, 0.9);
    }
    let boxes2 = postprocess_dbnet_heatmap(&prob, w, h, 200, 200, &cfg);
    assert_eq!(boxes2.len(), 2);
}

#[test]
fn dbnet_unclip_expansion_maps_scale_and_clamps_to_bounds() {
    // Non-uniform map->original scaling: map 10x20 -> orig 100x400 (sx=10, sy=20).
    let cfg = det_cfg(0.3, 0.4, 2.0, 100);
    let (w, h) = (10usize, 20usize);
    let mut prob = vec![0.0f32; w * h];
    // min_x=2, max_x=5 -> rect_w=4; min_y=3, max_y=5 -> rect_h=3.
    for x in 2..=5 {
        for y in 3..=5 {
            set_px(&mut prob, w, x, y, 0.95);
        }
    }
    let boxes = postprocess_dbnet_heatmap(&prob, w, h, 100, 400, &cfg);
    assert_eq!(boxes.len(), 1);
    let b = &boxes[0];
    // distance = area * unclip / perimeter = (4*3*2) / (2*(4+3)) = 24/14 = 12/7 map pixels.
    let d = 12.0f32 / 7.0;
    let exp_x = (2.0f32 - d).max(0.0) * 10.0;
    let exp_y = (3.0f32 - d).max(0.0) * 20.0;
    let exp_w = (4.0f32 + 2.0 * d) * 10.0;
    let exp_h = (3.0f32 + 2.0 * d) * 20.0;
    assert!((b.x - exp_x).abs() < 1e-3, "x={} expected={exp_x}", b.x);
    assert!((b.y - exp_y).abs() < 1e-3, "y={} expected={exp_y}", b.y);
    assert!(
        (b.width - exp_w).abs() < 1e-3,
        "w={} expected={exp_w}",
        b.width
    );
    assert!(
        (b.height - exp_h).abs() < 1e-3,
        "h={} expected={exp_h}",
        b.height
    );

    // Component touching map border with large unclip must stay within original bounds.
    let border_cfg = det_cfg(0.3, 0.4, 10.0, 100);
    let mut border_prob = vec![0.0f32; w * h];
    for x in 0..w {
        for y in 0..h {
            set_px(&mut border_prob, w, x, y, 0.99);
        }
    }
    let border_boxes = postprocess_dbnet_heatmap(&border_prob, w, h, 100, 400, &border_cfg);
    assert_eq!(border_boxes.len(), 1);
    let bb = &border_boxes[0];
    assert!(bb.x >= 0.0 && bb.y >= 0.0);
    assert!((bb.x + bb.width - 100.0).abs() < 1e-3);
    assert!((bb.y + bb.height - 400.0).abs() < 1e-3);
}

#[test]
fn dbnet_reading_order_top_to_bottom_left_to_right() {
    // Build boxes at 4 corners with clear separation.
    let cfg = det_cfg(0.3, 0.4, 0.4, 100);
    let (w, h) = (60usize, 60usize);
    let mut prob = vec![0.0f32; w * h];
    let put_block = |prob: &mut [f32], x0: usize, y0: usize| {
        for x in x0..x0 + 6 {
            for y in y0..y0 + 3 {
                set_px(prob, w, x, y, 0.9);
            }
        }
    };
    // Fill out of natural reading order positions (scan discovers top-left first anyway,
    // so we also mix same-line y offsets below).
    put_block(&mut prob, 40, 40); // bottom-right
    put_block(&mut prob, 5, 40); // bottom-left
    put_block(&mut prob, 40, 5); // top-right
    put_block(&mut prob, 5, 5); // top-left

    let boxes = postprocess_dbnet_heatmap(&prob, w, h, 600, 600, &cfg);
    assert_eq!(boxes.len(), 4);
    // Row 1: top-left then top-right.
    assert!(boxes[0].x < boxes[1].x);
    assert!(boxes[0].y < 100.0 && boxes[1].y < 100.0);
    // Row 2: bottom-left then bottom-right.
    assert!(boxes[2].x < boxes[3].x);
    assert!(boxes[2].y > 300.0 && boxes[3].y > 300.0);

    // Same visual line with slightly staggered y: smaller-x box must come first even when
    // its y is slightly larger (so it was discovered later in top-to-bottom pixel scan).
    let mut stagger = vec![0.0f32; w * h];
    for x in 40..44 {
        for y in 10..13 {
            set_px(&mut stagger, w, x, y, 0.9);
        }
    }
    for x in 2..5 {
        for y in 11..13 {
            set_px(&mut stagger, w, x, y, 0.9);
        }
    }
    let line_boxes = postprocess_dbnet_heatmap(&stagger, w, h, 600, 600, &cfg);
    assert_eq!(line_boxes.len(), 2);
    assert!(
        line_boxes[0].x < line_boxes[1].x,
        "left-to-right within line"
    );
    assert!(
        line_boxes[0].y > line_boxes[1].y,
        "test must genuinely reorder discovery order: {line_boxes:?}"
    );
}

#[test]
fn dbnet_max_candidates_keeps_highest_scores() {
    let (w, h) = (80usize, 20usize);
    let positions = [(2, 2), (20, 2), (38, 2), (56, 2), (70, 2)];
    let scores = [0.50f32, 0.60, 0.70, 0.80, 0.90];
    let mut prob = vec![0.0f32; w * h];
    for ((x, y), s) in positions.iter().zip(scores) {
        for dx in 0..3 {
            set_px(&mut prob, w, x + dx, *y, s);
        }
    }

    // Cap at 3 -> keep scores 0.70 (x=38), 0.80 (x=56), 0.90 (x=70).
    let cfg3 = det_cfg(0.3, 0.3, 0.5, 3);
    let boxes = postprocess_dbnet_heatmap(&prob, w, h, 800, 200, &cfg3);
    assert_eq!(boxes.len(), 3, "must truncate to max_candidates: {boxes:?}");
    // Expected surviving source x centers (in 800-wide orig, scale 10): ~38*10, ~56*10, ~70*10.
    let expected_centers = [390.0f32, 570.0, 710.0];
    for (b, center) in boxes.iter().zip(expected_centers) {
        let cx = b.x + b.width / 2.0;
        assert!(
            (cx - center).abs() < 20.0,
            "unexpected survivor center {cx}, expected ~{center}; all={boxes:?}"
        );
    }

    // Cap >= candidates keeps all.
    let cfg_all = det_cfg(0.3, 0.3, 0.5, 10);
    assert_eq!(
        postprocess_dbnet_heatmap(&prob, w, h, 800, 200, &cfg_all).len(),
        5
    );
    // Cap 0 truncates everything.
    let cfg_zero = det_cfg(0.3, 0.3, 0.5, 0);
    assert!(postprocess_dbnet_heatmap(&prob, w, h, 800, 200, &cfg_zero).is_empty());
}

fn make_logits(best_indices: &[(usize, f32)], num_classes: usize) -> Vec<f32> {
    let mut out = vec![0.01f32; best_indices.len() * num_classes];
    for (t, &(idx, conf)) in best_indices.iter().enumerate() {
        out[t * num_classes + idx] = conf;
    }
    out
}

#[test]
fn ctc_blank_separates_repeats_and_merges_adjacent_duplicates() {
    let dict = vec!["a".to_string(), "b".to_string()];
    // [1, 1, 0, 1] -> adjacent 1s merged, blank 0 resets repetition -> two 'a's.
    let logits = make_logits(&[(1, 0.8), (1, 0.95), (0, 0.99), (1, 0.6)], 3);
    let (text, score) = ctc_greedy_decode(&logits, 4, 3, &dict);
    assert_eq!(text, "aa");
    // Mean confidence averages emitted tokens (t0=0.8, t3=0.6); merged/blank frames excluded.
    assert!((score - 0.7).abs() < 1e-5, "unexpected mean score {score}");

    // Without blank in between, 4 consecutive 1s merge into one 'a'.
    let dup_logits = make_logits(&[(1, 0.5), (1, 0.6), (1, 0.7), (1, 0.8)], 3);
    let (text2, score2) = ctc_greedy_decode(&dup_logits, 4, 3, &dict);
    assert_eq!(text2, "a");
    assert!((score2 - 0.5).abs() < 1e-5);
}

#[test]
fn ctc_maps_dictionary_indices_and_space_index() {
    let dict = vec!["你".to_string(), "好".to_string()];
    // num_classes = 4 > dict.len() + 1 = 3 -> index 3 maps to space " ".
    let seq = [
        (1, 0.9),
        (2, 0.8),
        (3, 0.7),
        (3, 0.6),
        (0, 0.99),
        (3, 0.5),
        (2, 0.4),
    ];
    let logits = make_logits(&seq, 4);
    let (text, score) = ctc_greedy_decode(&logits, seq.len(), 4, &dict);
    assert_eq!(text, "你好  好");
    let expected_score = (0.9 + 0.8 + 0.7 + 0.5 + 0.4) / 5.0;
    assert!((score - expected_score).abs() < 1e-5);

    // When num_classes == dict.len() + 1, only indices 1..=dict.len() exist (no space index).
    let narrow_logits = make_logits(&[(1, 0.8), (2, 0.8), (2, 0.8)], 3);
    let (narrow_text, _) = ctc_greedy_decode(&narrow_logits, 3, 3, &dict);
    assert_eq!(narrow_text, "你好");
}

#[test]
fn ctc_handles_empty_blank_and_truncated_inputs() {
    let dict = vec!["a".to_string(), "b".to_string()];
    let blank_logits = make_logits(&[(0, 0.9), (0, 0.8)], 3);
    assert_eq!(
        ctc_greedy_decode(&blank_logits, 2, 3, &dict),
        (String::new(), 0.0)
    );
    assert_eq!(ctc_greedy_decode(&[], 0, 3, &dict), (String::new(), 0.0));
    assert_eq!(ctc_greedy_decode(&[], 2, 0, &dict), (String::new(), 0.0));

    // Only 1.5 frames of logits: trailing incomplete frame is ignored without panic.
    let partial = vec![0.1, 0.9, 0.0, 0.5, 0.4];
    let (text, score) = ctc_greedy_decode(&partial, 2, 3, &dict);
    assert_eq!(text, "a");
    assert!((score - 0.9).abs() < 1e-5);
}
