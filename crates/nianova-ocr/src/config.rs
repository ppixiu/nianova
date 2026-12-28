//! Minimal, anchor-tolerant YAML parser for PaddlePaddle `inference.yml` files.

use nianova_ext_sdk::Result;

/// Detection preprocessing/postprocessing parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct DetConfig {
    pub thresh: f32,
    pub box_thresh: f32,
    pub unclip_ratio: f32,
    pub max_candidates: usize,
    pub mean: [f32; 3],
    pub std: [f32; 3],
}

impl Default for DetConfig {
    fn default() -> Self {
        Self {
            thresh: 0.2,
            box_thresh: 0.4,
            unclip_ratio: 1.4,
            max_candidates: 3000,
            mean: [0.485, 0.456, 0.406],
            std: [0.229, 0.224, 0.225],
        }
    }
}

/// Recognition preprocessing/postprocessing parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct RecConfig {
    /// `[C, H, W]` from `PreProcess.RecResizeImg.image_shape`.
    pub image_shape: [usize; 3],
    pub character_dict: Vec<String>,
}

impl Default for RecConfig {
    fn default() -> Self {
        Self {
            image_shape: [3, 48, 320],
            character_dict: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct Line<'a> {
    indent: usize,
    content: &'a str,
}

fn collect_lines(yaml: &str) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    for raw in yaml.lines() {
        let raw = raw.trim_end_matches(['\r', '\t']);
        let indent = raw.bytes().take_while(|b| *b == b' ').count();
        let content = &raw[indent..];
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        out.push(Line { indent, content });
    }
    out
}

fn split_key(content: &str) -> Option<(&str, &str)> {
    let colon = content.find(':')?;
    let key = content[..colon].trim();
    let value = content[colon + 1..].trim_start();
    Some((key, value))
}

fn is_list_item(content: &str) -> bool {
    content == "-" || content.starts_with("- ")
}

fn strip_list_marker(content: &str) -> &str {
    let rest = content.strip_prefix('-').unwrap_or(content);
    rest.trim_start_matches(' ')
}

fn section_range(lines: &[Line<'_>], name: &str) -> Option<(usize, usize)> {
    let root_indent = lines.iter().map(|l| l.indent).min().unwrap_or(0);
    let start = lines.iter().position(|line| {
        line.indent == root_indent
            && split_key(line.content).is_some_and(|(k, v)| k == name && v.is_empty())
    })?;
    let start_indent = lines[start].indent;
    let mut end = lines.len();
    for (idx, line) in lines.iter().enumerate().skip(start + 1) {
        if line.indent <= start_indent {
            end = idx;
            break;
        }
    }
    Some((start, end))
}

/// Finds a top-level direct child key at the shallowest indentation of `range`.
fn find_direct_child(lines: &[Line<'_>], range: (usize, usize), key: &str) -> Option<usize> {
    let (start, end) = range;
    if start + 1 >= end || end > lines.len() {
        return None;
    }
    let child_indent = lines[start + 1..end].iter().map(|l| l.indent).min()?;
    (start + 1..end).find(|&idx| {
        lines[idx].indent == child_indent
            && !is_list_item(lines[idx].content)
            && split_key(lines[idx].content).is_some_and(|(k, _)| k == key)
    })
}

fn find_op_key(lines: &[Line<'_>], range: (usize, usize), op_name: &str) -> Option<usize> {
    let (start, end) = range;
    (start + 1..end).find(|&idx| {
        let line = lines[idx];
        is_list_item(line.content)
            && split_key(strip_list_marker(line.content)).is_some_and(|(k, _)| k == op_name)
    })
}

fn item_child_range(lines: &[Line<'_>], list_idx: usize, block_end: usize) -> (usize, usize) {
    let indent = lines[list_idx].indent;
    let mut end = block_end.min(lines.len());
    for (idx, line) in lines
        .iter()
        .enumerate()
        .skip(list_idx + 1)
        .take(end.saturating_sub(list_idx + 1))
    {
        if line.indent <= indent {
            end = idx;
            break;
        }
    }
    (list_idx, end)
}

/// Decodes a YAML scalar handling single-quote `''` and double-quote escapes.
/// Unquoted scalars preserve non-ASCII whitespace (e.g. U+3000) and ignore anchors/tags.
fn decode_scalar(raw_value: &str) -> String {
    let trimmed_start = raw_value.trim_start_matches([' ', '\t']);
    if let Some(rest) = trimmed_start.strip_prefix('\'') {
        let mut chars = rest.chars().peekable();
        let mut out = String::new();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    break;
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if let Some(rest) = trimmed_start.strip_prefix('"') {
        let mut chars = rest.chars().peekable();
        let mut out = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => break,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('b') => out.push('\u{0008}'),
                    Some('f') => out.push('\u{000C}'),
                    Some('0') => out.push('\0'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some('x') => {
                        let hex: String = chars.by_ref().take(2).collect();
                        if let Ok(v) = u32::from_str_radix(&hex, 16)
                            && let Some(c) = char::from_u32(v)
                        {
                            out.push(c);
                        }
                    }
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(v) = u32::from_str_radix(&hex, 16)
                            && let Some(c) = char::from_u32(v)
                        {
                            out.push(c);
                        }
                    }
                    Some('U') => {
                        let hex: String = chars.by_ref().take(8).collect();
                        if let Ok(v) = u32::from_str_radix(&hex, 16)
                            && let Some(c) = char::from_u32(v)
                        {
                            out.push(c);
                        }
                    }
                    Some(other) => out.push(other),
                    None => break,
                },
                other => out.push(other),
            }
        }
        return out;
    }

    // Plain scalar: skip leading anchor (`&id`) or tag tokens, strip trailing ` #` comments.
    let mut rest = trimmed_start;
    loop {
        if rest.starts_with('&') || rest.starts_with("!!") {
            if let Some(sp) = rest.find(' ') {
                rest = rest[sp..].trim_start_matches(' ');
                continue;
            } else {
                return String::new();
            }
        }
        break;
    }
    if let Some(alias) = rest.strip_prefix('*') {
        if let Some(sp) = alias.find(' ') {
            rest = alias[sp..].trim_start_matches(' ');
        } else {
            return rest.to_owned();
        }
    }
    let without_comment = rest.find(" #").map_or(rest, |pos| &rest[..pos]);
    without_comment
        .trim_end_matches([' ', '\t', '\r'])
        .to_owned()
}

fn split_flow_items(inner: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            ',' => {
                items.push(&inner[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = &inner[start..];
    if !tail.trim().is_empty() || !items.is_empty() {
        items.push(tail);
    }
    items
}

fn parse_list_at(lines: &[Line<'_>], key_idx: usize, range_end: usize) -> Vec<String> {
    let (_, inline_value) = split_key(lines[key_idx].content).unwrap_or(("", ""));
    let inline_value = inline_value.trim();
    if inline_value.starts_with('[') && inline_value.ends_with(']') && inline_value.len() >= 2 {
        return split_flow_items(&inline_value[1..inline_value.len() - 1])
            .into_iter()
            .map(decode_scalar)
            .collect();
    }

    let key_indent = lines[key_idx].indent;
    let mut out = Vec::new();
    for line in lines
        .iter()
        .take(range_end.min(lines.len()))
        .skip(key_idx + 1)
    {
        if line.indent < key_indent {
            break;
        }
        if !is_list_item(line.content) {
            if line.indent == key_indent {
                break;
            }
            continue;
        }
        out.push(decode_scalar(strip_list_marker(line.content)));
    }
    out
}

/// Parses PP-OCR detection `inference.yml` (defaults applied for missing keys).
pub fn parse_det_config(yaml: &str) -> Result<DetConfig> {
    let lines = collect_lines(yaml);
    let mut cfg = DetConfig::default();

    if let Some(post_range) = section_range(&lines, "PostProcess") {
        for (key, setter) in [
            ("thresh", 0u8),
            ("box_thresh", 1),
            ("unclip_ratio", 2),
            ("max_candidates", 3),
        ] {
            let Some(idx) = find_direct_child(&lines, post_range, key) else {
                continue;
            };
            let Some((_, val)) = split_key(lines[idx].content) else {
                continue;
            };
            let scalar = decode_scalar(val);
            match setter {
                0 => {
                    if let Ok(v) = scalar.parse::<f32>()
                        && v.is_finite()
                        && v > 0.0
                    {
                        cfg.thresh = v;
                    }
                }
                1 => {
                    if let Ok(v) = scalar.parse::<f32>()
                        && v.is_finite()
                        && v > 0.0
                    {
                        cfg.box_thresh = v;
                    }
                }
                2 => {
                    if let Ok(v) = scalar.parse::<f32>()
                        && v.is_finite()
                        && v > 0.0
                    {
                        cfg.unclip_ratio = v;
                    }
                }
                _ => {
                    if let Ok(v) = scalar.parse::<usize>()
                        && v > 0
                    {
                        cfg.max_candidates = v;
                    }
                }
            }
        }
    }

    if let Some(pre_range) = section_range(&lines, "PreProcess")
        && let Some(norm_idx) = find_op_key(&lines, pre_range, "NormalizeImage")
    {
        let norm_block = item_child_range(&lines, norm_idx, pre_range.1);
        for (key, is_mean) in [("mean", true), ("std", false)] {
            if let Some(idx) = find_direct_child(&lines, norm_block, key) {
                let values: Vec<f32> = parse_list_at(&lines, idx, norm_block.1)
                    .iter()
                    .filter_map(|s| s.parse::<f32>().ok())
                    .collect();
                if values.len() == 3 {
                    let arr = [values[0], values[1], values[2]];
                    if is_mean {
                        cfg.mean = arr;
                    } else {
                        cfg.std = arr;
                    }
                }
            }
        }
    }

    Ok(cfg)
}

/// Parses PP-OCR recognition `inference.yml` (`image_shape` and full `character_dict`).
pub fn parse_rec_config(yaml: &str) -> Result<RecConfig> {
    let lines = collect_lines(yaml);
    let mut cfg = RecConfig::default();

    if let Some(pre_range) = section_range(&lines, "PreProcess")
        && let Some(rec_idx) = find_op_key(&lines, pre_range, "RecResizeImg")
    {
        let rec_block = item_child_range(&lines, rec_idx, pre_range.1);
        if let Some(shape_idx) = find_direct_child(&lines, rec_block, "image_shape") {
            let values: Vec<usize> = parse_list_at(&lines, shape_idx, rec_block.1)
                .iter()
                .filter_map(|s| s.trim().parse::<usize>().ok())
                .collect();
            if values.len() == 3 && values.iter().all(|v| *v > 0) {
                cfg.image_shape = [values[0], values[1], values[2]];
            }
        }
    }

    if let Some(post_range) = section_range(&lines, "PostProcess")
        && let Some(dict_idx) = find_direct_child(&lines, post_range, "character_dict")
    {
        cfg.character_dict = parse_list_at(&lines, dict_idx, post_range.1);
    }

    Ok(cfg)
}
