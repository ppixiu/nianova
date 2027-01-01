//! Map title matches back to UTF-8 byte ranges in the original text.

use std::ops::Range;

use ib_pinyin::matcher::PinyinMatcher;
use nianova_ext_sdk::SearchResultItem;
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    ParsedQuery, SearchEngine,
    exclusion::normalize_dir_key,
    has_cjk,
    search::{PINYIN_NOTATIONS, name_stem, pinyin_score, score_ascii_direct},
};

fn normalize_ranges(mut ranges: Vec<Range<usize>>, title: &str) -> Vec<Range<usize>> {
    ranges.retain(|r| {
        r.start < r.end && title.is_char_boundary(r.start) && title.is_char_boundary(r.end)
    });
    ranges.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

pub fn literal_title_highlights(query: &str, title: &str) -> Vec<Range<usize>> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let folded = title.to_lowercase();
    let mut offsets = Vec::with_capacity(folded.len());
    for (start, grapheme) in title.grapheme_indices(true) {
        let len = grapheme
            .chars()
            .flat_map(char::to_lowercase)
            .map(char::len_utf8)
            .sum();
        offsets.extend(std::iter::repeat_n(start..start + grapheme.len(), len));
    }
    normalize_ranges(
        folded
            .match_indices(&query)
            .filter_map(|(start, _)| {
                Some(offsets.get(start)?.start..offsets.get(start + query.len() - 1)?.end)
            })
            .collect(),
        title,
    )
}

pub fn ranked_title_highlights(query: &str, hits: &[SearchResultItem]) -> Vec<Vec<Range<usize>>> {
    let query = query.trim();
    if query.is_empty() {
        return vec![Vec::new(); hits.len()];
    }
    let parsed = ParsedQuery::parse(query);
    if !parsed.is_simple_single_term() && !parsed.is_single_path_term() {
        return advanced_title_highlights(&parsed, hits);
    }

    let lower = query.to_lowercase();
    if query.contains(['/', '\\']) {
        let key = normalize_dir_key(query);
        let split = key.rsplit_once('/');
        return hits
            .iter()
            .map(|hit| {
                let Some((prefix, leaf)) = split else {
                    return Vec::new();
                };
                let parent_matches = hit.file_entry.as_ref().is_some_and(|entry| {
                    normalize_dir_key(&entry.parent_dir)
                        .trim_end_matches('/')
                        .ends_with(prefix)
                });
                if !leaf.is_empty()
                    && parent_matches
                    && normalize_dir_key(&hit.title).starts_with(leaf)
                {
                    literal_title_highlights(leaf, &hit.title)
                        .into_iter()
                        .take(1)
                        .collect()
                } else {
                    Vec::new()
                }
            })
            .collect();
    }
    if !query.is_ascii() {
        return hits
            .iter()
            .map(|hit| literal_title_highlights(&lower, &hit.title))
            .collect();
    }
    let pinyin = build_pinyin(lower.as_str());
    let atom = Atom::new(
        &lower,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
        false,
    );
    let mut fuzzy = Matcher::new(Config::DEFAULT.match_paths());
    let mut buffer = Vec::new();
    let mut indices = Vec::new();
    hits.iter()
        .map(|hit| {
            let is_dir = hit.file_entry.as_ref().is_some_and(|entry| entry.is_dir);
            highlight_one_term(
                &lower,
                Some(&pinyin),
                Some(&atom),
                is_dir,
                &hit.title,
                &mut fuzzy,
                &mut buffer,
                &mut indices,
            )
        })
        .collect()
}

fn build_pinyin(lower: &str) -> PinyinMatcher<'_> {
    PinyinMatcher::builder(lower)
        .pinyin_data(SearchEngine::new().pinyin_data)
        .pinyin_notations(PINYIN_NOTATIONS)
        .is_pattern_partial(true)
        .analyze(true)
        .build()
}

struct HighlightTerm {
    lower: String,
    literal_only: bool,
}

fn advanced_title_highlights(
    parsed: &ParsedQuery,
    hits: &[SearchResultItem],
) -> Vec<Vec<Range<usize>>> {
    let mut terms: Vec<HighlightTerm> = Vec::new();
    let mut push_term = |candidate: &str, literal_only: bool| {
        let c = candidate.trim().to_lowercase();
        if c.is_empty() {
            return;
        }
        if let Some(existing) = terms.iter_mut().find(|t| t.lower == c) {
            existing.literal_only |= literal_only;
            return;
        }
        terms.push(HighlightTerm {
            lower: c,
            literal_only,
        });
    };

    for branch in &parsed.branches {
        for term in &branch.positive {
            if term.is_glob {
                for piece in term.lower.split(['*', '?']) {
                    let piece = piece.trim();
                    if piece.chars().any(char::is_alphanumeric) {
                        push_term(piece, false);
                    }
                }
            } else if term.has_sep {
                let leaf = term.lower.rsplit(['/', '\\']).next().unwrap_or_default();
                push_term(leaf, term.is_quoted);
            } else {
                push_term(&term.lower, term.is_quoted);
            }
        }
    }

    if terms.is_empty() {
        return vec![Vec::new(); hits.len()];
    }

    let pinyins: Vec<Option<PinyinMatcher<'_>>> = terms
        .iter()
        .map(|t| (!t.literal_only && t.lower.is_ascii()).then(|| build_pinyin(t.lower.as_str())))
        .collect();
    let atoms: Vec<Option<Atom>> = terms
        .iter()
        .map(|t| {
            (!t.literal_only && t.lower.is_ascii()).then(|| {
                Atom::new(
                    t.lower.as_str(),
                    CaseMatching::Ignore,
                    Normalization::Smart,
                    AtomKind::Fuzzy,
                    false,
                )
            })
        })
        .collect();

    let mut fuzzy = Matcher::new(Config::DEFAULT.match_paths());
    let mut buffer = Vec::new();
    let mut indices = Vec::new();
    hits.iter()
        .map(|hit| {
            let is_dir = hit.file_entry.as_ref().is_some_and(|entry| entry.is_dir);
            let mut all = Vec::new();
            for (i, term) in terms.iter().enumerate() {
                if term.literal_only {
                    all.extend(literal_title_highlights(&term.lower, &hit.title));
                    continue;
                }
                all.extend(highlight_one_term(
                    &term.lower,
                    pinyins[i].as_ref(),
                    atoms[i].as_ref(),
                    is_dir,
                    &hit.title,
                    &mut fuzzy,
                    &mut buffer,
                    &mut indices,
                ));
            }
            normalize_ranges(all, &hit.title)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn highlight_one_term(
    lower: &str,
    pinyin: Option<&PinyinMatcher<'_>>,
    atom: Option<&Atom>,
    is_dir: bool,
    title: &str,
    fuzzy: &mut Matcher,
    buffer: &mut Vec<char>,
    indices: &mut Vec<u32>,
) -> Vec<Range<usize>> {
    if !lower.is_ascii() {
        return literal_title_highlights(lower, title);
    }
    let stem = if is_dir { title } else { name_stem(title) };
    let direct = score_ascii_direct(title, stem, is_dir, lower);
    if has_cjk(title) {
        if let Some(m) = pinyin.and_then(|pm| pm.find(title))
            && direct.is_none_or(|score| {
                pinyin_score(m.start(), m.end(), m.is_pattern_partial(), stem.len()) > score
            })
        {
            return normalize_ranges(std::iter::once(m.start()..m.end()).collect(), title);
        }
        return direct.map_or_else(Vec::new, |_| literal_title_highlights(lower, title));
    }
    if direct.is_some() {
        return literal_title_highlights(lower, title);
    }
    if lower.len() > title.len() {
        return Vec::new();
    }
    indices.clear();
    let Some(atom) = atom else {
        return Vec::new();
    };
    if atom
        .indices(Utf32Str::new(title, buffer), fuzzy, indices)
        .is_none()
    {
        return Vec::new();
    }
    let graphemes: Vec<_> = title
        .grapheme_indices(true)
        .map(|(at, g)| at..at + g.len())
        .collect();
    normalize_ranges(
        indices
            .iter()
            .filter_map(|idx| graphemes.get(*idx as usize).cloned())
            .collect(),
        title,
    )
}
