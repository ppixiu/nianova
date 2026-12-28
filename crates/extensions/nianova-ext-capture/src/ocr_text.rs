//! Pure text post-processing helpers for OCR results.

/// Merges soft line breaks inside ordinary paragraphs while preserving blank-line paragraph
/// boundaries and list-item line breaks.
pub fn merge_line_breaks(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut current = Vec::new();
    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push(trimmed.to_owned());
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }

    blocks
        .into_iter()
        .map(|lines| {
            let mut iter = lines.into_iter();
            let Some(first) = iter.next() else {
                return String::new();
            };
            let mut prev_is_list = is_list_item(&first);
            let mut out = first;
            for line in iter {
                let current_is_list = is_list_item(&line);
                if current_is_list || prev_is_list {
                    out.push('\n');
                    out.push_str(&line);
                } else {
                    append_merged_line(&mut out, &line);
                }
                prev_is_list = current_is_list;
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn append_merged_line(out: &mut String, line: &str) {
    let Some(next_char) = line.chars().next() else {
        return;
    };
    let last_char = out.chars().last();
    // Letter + hyphen line break (e.g. "informa-" + "tion") joins without hyphen or space.
    if last_char == Some('-')
        && next_char.is_ascii_alphabetic()
        && let Some(prev) = out[..out.len() - 1].chars().last()
        && prev.is_ascii_alphabetic()
    {
        out.pop();
        out.push_str(line);
        return;
    }
    if last_char.is_some_and(is_cjk_or_fullwidth) && is_cjk_or_fullwidth(next_char) {
        out.push_str(line);
    } else {
        out.push(' ');
        out.push_str(line);
    }
}

fn is_list_item(line: &str) -> bool {
    if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("• ") {
        return true;
    }
    let digits = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    let rest = &line[digits..];
    rest.starts_with(". ") || rest.starts_with("、")
}

fn is_cjk_or_fullwidth(c: char) -> bool {
    matches!(
        c as u32,
        0x2E80..=0x2FDF
            | 0x3000..=0x303F
            | 0x31C0..=0x31EF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

#[cfg(test)]
mod tests {
    use super::{is_cjk_or_fullwidth, is_list_item, merge_line_breaks};

    #[test]
    fn empty_and_whitespace_only_input_returns_empty() {
        assert_eq!(merge_line_breaks(""), "");
        assert_eq!(merge_line_breaks("   \t  "), "");
        assert_eq!(merge_line_breaks("\n\n\r\n\r  \n\n"), "");
        assert_eq!(merge_line_breaks(" \r\n \r \t \n "), "");
    }

    #[test]
    fn normalizes_crlf_and_cr_and_trims_outer_blank_lines() {
        assert_eq!(merge_line_breaks("alpha\rbeta"), "alpha beta");
        assert_eq!(
            merge_line_breaks("\r\n\r  \n中文第一行\r\n第二行\r\n\r\n\r\n第三行\n\n"),
            "中文第一行第二行\n\n第三行"
        );
    }

    #[test]
    fn collapses_consecutive_blank_lines_into_single_paragraph_gap() {
        assert_eq!(merge_line_breaks("alpha\n\n\n\nbeta"), "alpha\n\nbeta");
        assert_eq!(
            merge_line_breaks("alpha\n \n\t\nbeta"),
            "alpha\n\nbeta",
            "whitespace-only separator lines still mark paragraph boundaries"
        );
        assert_eq!(merge_line_breaks("中文。\n\n英文"), "中文。\n\n英文");
    }

    #[test]
    fn preserves_list_item_line_breaks_for_all_supported_markers() {
        let raw = "- alpha\n* beta\n• gamma\n1. delta\n2、epsilon\n3、zeta";
        assert_eq!(merge_line_breaks(raw), raw);

        assert_eq!(
            merge_line_breaks("intro line\n- item one\n- item two\n1. numbered"),
            "intro line\n- item one\n- item two\n1. numbered"
        );
        assert_eq!(
            merge_line_breaks("  - trimmed  \n  1、 trimmed num "),
            "- trimmed\n1、 trimmed num"
        );
        assert_eq!(
            merge_line_breaks("- first item\nwrapped continuation"),
            "- first item\nwrapped continuation",
            "continuation right after a list item keeps its line break"
        );
    }

    #[test]
    fn non_list_numeric_or_dash_lines_merge_normally() {
        assert_eq!(merge_line_breaks("1.\nitem"), "1. item");
        assert_eq!(merge_line_breaks("v1.\nitem"), "v1. item");
        assert_eq!(merge_line_breaks("2) item\nnext"), "2) item next");
        assert!(is_list_item("- a"));
        assert!(is_list_item("* a"));
        assert!(is_list_item("• a"));
        assert!(is_list_item("12. a"));
        assert!(is_list_item("12、a"));
        assert!(!is_list_item("-a"));
        assert!(!is_list_item("1.a"));
        assert!(!is_list_item("version 1. a"));
    }

    #[test]
    fn joins_english_letter_hyphen_breaks_and_keeps_other_hyphens() {
        assert_eq!(merge_line_breaks("algo-\nrithm"), "algorithm");
        assert_eq!(merge_line_breaks("hyphen-\nated word"), "hyphenated word");
        assert_eq!(merge_line_breaks("foo-\nBar"), "fooBar");

        // Hyphens inside a line are untouched; non-letter neighbors never drop the hyphen.
        assert_eq!(
            merge_line_breaks("state-of-the-art\nsystem"),
            "state-of-the-art system"
        );
        assert_eq!(merge_line_breaks("123-\n456"), "123- 456");
        assert_eq!(merge_line_breaks("word -\nnext"), "word - next");
        assert_eq!(merge_line_breaks("--\nword"), "-- word");
        assert_eq!(merge_line_breaks("中文-\n测试"), "中文- 测试");
        assert_eq!(merge_line_breaks("word-\n!bang"), "word- !bang");
    }

    #[test]
    fn cjk_and_fullwidth_punctuation_join_without_space_and_english_uses_space() {
        assert_eq!(merge_line_breaks("你好\n世界"), "你好世界");
        assert_eq!(merge_line_breaks("你好，\n世界。"), "你好，世界。");
        assert_eq!(merge_line_breaks("你好！？\n下一句"), "你好！？下一句");
        assert_eq!(merge_line_breaks("第一行\n（续）"), "第一行（续）");
        assert_eq!(merge_line_breaks("「引用」\n続き"), "「引用」続き");

        assert_eq!(merge_line_breaks("hello\nworld"), "hello world");
        assert_eq!(merge_line_breaks("  hello  \n   world  "), "hello world");
        assert_eq!(merge_line_breaks("中文\nEnglish"), "中文 English");
        assert_eq!(merge_line_breaks("English\n中文"), "English 中文");
        assert_eq!(merge_line_breaks("中文\n123"), "中文 123");
        assert_eq!(merge_line_breaks("版本 1.0\n发布"), "版本 1.0 发布");
    }

    #[test]
    fn cjk_range_helper_matches_boundaries() {
        for ch in [
            '漢', '。', '、', '，', '（', '）', '：', '！', '\u{2E80}', '\u{FF00}',
        ] {
            assert!(is_cjk_or_fullwidth(ch), "{ch:?} should be CJK/fullwidth");
        }
        for ch in ['a', 'Z', '1', '-', ' ', '.', ',', '!', '\u{2000}'] {
            assert!(
                !is_cjk_or_fullwidth(ch),
                "{ch:?} should not be CJK/fullwidth"
            );
        }
    }
}
