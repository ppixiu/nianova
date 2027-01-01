//! Advanced query parser: multi-term AND, `|` / `OR` branches, negation, wildcards and metadata filters.

use nianova_ext_sdk::FileCategory;

use crate::exclusion::normalize_dir_key;
use crate::ranking::DAY_MS;

/// Comparison operator for `size:` filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareOp {
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
}

impl CompareOp {
    #[inline]
    pub fn matches(self, actual: u64, expected: u64) -> bool {
        match self {
            Self::Lt => actual < expected,
            Self::Le => actual <= expected,
            Self::Eq => actual == expected,
            Self::Ge => actual >= expected,
            Self::Gt => actual > expected,
        }
    }
}

/// `size:` filter predicate in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeFilter {
    pub op: CompareOp,
    pub bytes: u64,
}

impl SizeFilter {
    #[inline]
    pub fn matches(&self, size: u64) -> bool {
        self.op.matches(size, self.bytes)
    }
}

/// `dm:` / `modified:` filter predicate. Timestamps in the store are Unix seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DateFilter {
    Today,
    Yesterday,
    LastDays(i64),
    /// Millisecond range `[start_ms, end_ms)`.
    Range {
        start_ms: i64,
        end_ms: i64,
    },
}

impl DateFilter {
    pub fn matches(&self, modified_ts: i64, now_ms: i64) -> bool {
        if modified_ts <= 0 {
            return false;
        }
        // Store timestamps are Unix seconds; tolerate callers passing millisecond epochs too.
        let ms = if modified_ts > 50_000_000_000 {
            modified_ts
        } else {
            modified_ts.saturating_mul(1000)
        };
        match self {
            Self::Today => {
                let day_start = now_ms.div_euclid(DAY_MS).saturating_mul(DAY_MS);
                ms >= day_start && ms < day_start.saturating_add(DAY_MS)
            }
            Self::Yesterday => {
                let day_start = now_ms.div_euclid(DAY_MS).saturating_mul(DAY_MS);
                let prev_start = day_start.saturating_sub(DAY_MS);
                ms >= prev_start && ms < day_start
            }
            Self::LastDays(days) => ms >= now_ms.saturating_sub(days.saturating_mul(DAY_MS)),
            Self::Range { start_ms, end_ms } => ms >= *start_ms && ms < *end_ms,
        }
    }
}

/// `type:` / `is:` filter kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeFilter {
    Dir,
    File,
    Category(FileCategory),
}

/// Structured filter predicate attached to an AND branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryFilter {
    Ext {
        exts: Vec<String>,
        negated: bool,
    },
    Type {
        kind: TypeFilter,
        negated: bool,
    },
    /// `query` is normalized via `normalize_dir_key` (lowercase, `/` separators).
    In {
        query: String,
        negated: bool,
    },
    Modified {
        filter: DateFilter,
        negated: bool,
    },
    Size {
        filter: SizeFilter,
        negated: bool,
    },
}

impl QueryFilter {
    pub fn is_negated(&self) -> bool {
        match self {
            Self::Ext { negated, .. }
            | Self::Type { negated, .. }
            | Self::In { negated, .. }
            | Self::Modified { negated, .. }
            | Self::Size { negated, .. } => *negated,
        }
    }

    fn set_negated(&mut self, value: bool) {
        match self {
            Self::Ext { negated, .. }
            | Self::Type { negated, .. }
            | Self::In { negated, .. }
            | Self::Modified { negated, .. }
            | Self::Size { negated, .. } => *negated = value,
        }
    }

    /// Evaluation cost priority: type -> ext -> size/date -> path substring.
    pub(crate) fn priority(&self) -> u8 {
        match self {
            Self::Type { .. } => 0,
            Self::Ext { .. } => 1,
            Self::Size { .. } | Self::Modified { .. } => 2,
            Self::In { .. } => 3,
        }
    }
}

/// Positive or negative search term (plain, quoted phrase or glob).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryTerm {
    pub raw: String,
    pub lower: String,
    pub is_quoted: bool,
    pub is_glob: bool,
    pub has_sep: bool,
}

impl QueryTerm {
    pub fn new(raw: String, is_quoted: bool) -> Self {
        let lower = raw.to_lowercase();
        let is_glob = !is_quoted && raw.contains(['*', '?']);
        let has_sep = raw.contains('/') || raw.contains('\\');
        Self {
            raw,
            lower,
            is_quoted,
            is_glob,
            has_sep,
        }
    }

    pub fn is_ascii(&self) -> bool {
        self.raw.is_ascii()
    }

    pub fn is_plain_ascii(&self) -> bool {
        self.is_ascii() && !self.is_glob && !self.has_sep && !self.lower.is_empty()
    }

    /// 26-bit ASCII letter mask used for filename pre-filter pruning.
    pub fn letter_mask(&self) -> u32 {
        if self.is_plain_ascii() {
            ascii_letter_mask(&self.lower)
        } else {
            0
        }
    }
}

/// One AND clause. Multiple clauses are OR'd together.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryBranch {
    pub positive: Vec<QueryTerm>,
    pub negative: Vec<QueryTerm>,
    pub filters: Vec<QueryFilter>,
}

impl QueryBranch {
    pub fn is_empty(&self) -> bool {
        self.positive.is_empty() && self.negative.is_empty() && self.filters.is_empty()
    }

    /// Combined 26-bit ASCII letter mask across plain ASCII positive terms.
    pub fn required_letters(&self) -> u32 {
        self.positive
            .iter()
            .fold(0u32, |acc, t| acc | t.letter_mask())
    }
}

/// Parsed advanced query. `branches` is OR'd; terms/filters inside a branch are AND'd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedQuery {
    pub raw: String,
    pub branches: Vec<QueryBranch>,
}

impl ParsedQuery {
    pub fn parse(query: &str) -> Self {
        let trimmed = query.trim();
        let items = lex(trimmed);
        let mut branches = vec![QueryBranch::default()];
        for item in items {
            match item {
                LexItem::Or => branches.push(QueryBranch::default()),
                LexItem::Term(tok) => apply_token(branches.last_mut().expect("non-empty"), tok),
            }
        }
        branches.retain(|b| !b.is_empty());
        if branches.is_empty() {
            if trimmed.is_empty() {
                branches.push(QueryBranch::default());
            } else {
                let literal = trimmed.replace('"', "");
                let literal = if literal.is_empty() {
                    trimmed.to_owned()
                } else {
                    literal
                };
                branches.push(QueryBranch {
                    positive: vec![QueryTerm::new(literal, false)],
                    ..QueryBranch::default()
                });
            }
        }
        Self {
            raw: trimmed.to_owned(),
            branches,
        }
    }

    /// Fast path: exactly one plain non-glob, non-path, unquoted positive term.
    pub fn is_simple_single_term(&self) -> bool {
        if self.branches.len() != 1 {
            return false;
        }
        let b = &self.branches[0];
        if !b.negative.is_empty() || !b.filters.is_empty() || b.positive.len() != 1 {
            return false;
        }
        let t = &b.positive[0];
        !t.is_quoted && !t.is_glob && !t.has_sep && !t.lower.is_empty()
    }

    /// Single unquoted non-glob path query such as `src/main` or `docs\arch`.
    pub fn is_single_path_term(&self) -> bool {
        if self.branches.len() != 1 {
            return false;
        }
        let b = &self.branches[0];
        if !b.negative.is_empty() || !b.filters.is_empty() || b.positive.len() != 1 {
            return false;
        }
        let t = &b.positive[0];
        !t.is_quoted && !t.is_glob && t.has_sep && !t.lower.is_empty()
    }
}

#[derive(Debug)]
struct LexToken {
    prefix: Option<char>,
    body: String,
    quoted: bool,
}

#[derive(Debug)]
enum LexItem {
    Term(LexToken),
    Or,
}

fn lex(input: &str) -> Vec<LexItem> {
    if input.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut it = input.char_indices().peekable();
    while let Some(&(_, c)) = it.peek() {
        if c.is_whitespace() {
            it.next();
            continue;
        }
        if c == '|' {
            it.next();
            out.push(LexItem::Or);
            continue;
        }

        let mut prefix = None;
        if c == '-' || c == '!' {
            it.next();
            match it.peek().map(|&(_, pc)| pc) {
                Some(pc) if !pc.is_whitespace() && pc != '|' => {
                    prefix = Some(c);
                }
                _ => {
                    // Standalone `-` or `!` is treated as a normal word.
                    out.push(LexItem::Term(LexToken {
                        prefix: None,
                        body: c.to_string(),
                        quoted: false,
                    }));
                    continue;
                }
            }
        }

        let Some(&(_, next_c)) = it.peek() else {
            if let Some(p) = prefix {
                out.push(LexItem::Term(LexToken {
                    prefix: None,
                    body: p.to_string(),
                    quoted: false,
                }));
            }
            break;
        };

        if next_c == '"' {
            it.next(); // opening quote
            let mut body = String::new();
            let mut closed = false;
            for (_, ch) in it.by_ref() {
                if ch == '"' {
                    closed = true;
                    break;
                }
                body.push(ch);
            }
            if !closed {
                return lex_fallback(input);
            }
            let mut quoted = true;
            if let Some(&(_, after)) = it.peek()
                && !after.is_whitespace()
                && after != '|'
            {
                quoted = false;
                while let Some(&(_, ch)) = it.peek() {
                    if ch.is_whitespace() || ch == '|' {
                        break;
                    }
                    body.push(ch);
                    it.next();
                }
            }
            if body.trim().is_empty() && prefix.is_none() {
                continue;
            }
            out.push(LexItem::Term(LexToken {
                prefix,
                body,
                quoted,
            }));
        } else {
            let mut body = String::new();
            while let Some(&(_, ch)) = it.peek() {
                if ch.is_whitespace() || ch == '|' {
                    break;
                }
                if ch == '"' && body.ends_with(':') {
                    it.next(); // opening quote after `key:`
                    let mut closed = false;
                    for (_, qc) in it.by_ref() {
                        if qc == '"' {
                            closed = true;
                            break;
                        }
                        body.push(qc);
                    }
                    if !closed {
                        return lex_fallback(input);
                    }
                    continue;
                }
                body.push(ch);
                it.next();
            }
            if body.is_empty() {
                continue;
            }
            if prefix.is_none() && body == "OR" {
                out.push(LexItem::Or);
            } else {
                out.push(LexItem::Term(LexToken {
                    prefix,
                    body,
                    quoted: false,
                }));
            }
        }
    }
    out
}

fn lex_fallback(input: &str) -> Vec<LexItem> {
    let spaced = input.replace('|', " | ");
    let mut out = Vec::new();
    for raw in spaced.split_whitespace() {
        if raw == "|" || raw == "OR" {
            out.push(LexItem::Or);
            continue;
        }
        let cleaned: String = raw.chars().filter(|c| *c != '"').collect();
        if cleaned.is_empty() {
            continue;
        }
        let mut prefix = None;
        let mut body = cleaned.as_str();
        if let Some(first) = cleaned.chars().next()
            && (first == '-' || first == '!')
        {
            let rest = &cleaned[first.len_utf8()..];
            if !rest.is_empty() {
                prefix = Some(first);
                body = rest;
            }
        }
        out.push(LexItem::Term(LexToken {
            prefix,
            body: body.to_owned(),
            quoted: false,
        }));
    }
    out
}

fn apply_token(branch: &mut QueryBranch, tok: LexToken) {
    if tok.quoted {
        if tok.body.is_empty() {
            return;
        }
        let term = QueryTerm::new(tok.body, true);
        if tok.prefix.is_some() {
            branch.negative.push(term);
        } else {
            branch.positive.push(term);
        }
        return;
    }

    if tok.body.is_empty() {
        if let Some(p) = tok.prefix {
            branch.positive.push(QueryTerm::new(p.to_string(), false));
        }
        return;
    }

    if tok.prefix.is_some() {
        if let Some(mut filter) = parse_filter(&tok.body) {
            filter.set_negated(!filter.is_negated());
            branch.filters.push(filter);
        } else {
            branch.negative.push(QueryTerm::new(tok.body, false));
        }
        return;
    }

    if let Some(filter) = parse_filter(&tok.body) {
        branch.filters.push(filter);
    } else {
        branch.positive.push(QueryTerm::new(tok.body, false));
    }
}

fn parse_filter(body: &str) -> Option<QueryFilter> {
    let (key, value) = body.split_once(':')?;
    if value.trim().is_empty() {
        return None;
    }
    match key.to_ascii_lowercase().as_str() {
        "ext" => {
            let exts = parse_ext_list(value);
            (!exts.is_empty()).then_some(QueryFilter::Ext {
                exts,
                negated: false,
            })
        }
        "type" | "is" => parse_type_kind(value).map(|kind| QueryFilter::Type {
            kind,
            negated: false,
        }),
        "in" | "path" => {
            let query = normalize_dir_key(value);
            (!query.is_empty()).then_some(QueryFilter::In {
                query,
                negated: false,
            })
        }
        "dm" | "modified" => parse_date_filter(value).map(|filter| QueryFilter::Modified {
            filter,
            negated: false,
        }),
        "size" => parse_size_filter(value).map(|filter| QueryFilter::Size {
            filter,
            negated: false,
        }),
        _ => None,
    }
}

fn parse_ext_list(value: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in value.split([',', ';']) {
        let mut s = item.trim();
        if let Some(rest) = s.strip_prefix("*.") {
            s = rest;
        }
        s = s.trim_start_matches('.').trim();
        if s.is_empty() {
            continue;
        }
        if s.chars()
            .any(|c| c.is_whitespace() || matches!(c, ':' | '/' | '\\' | '*' | '?' | '"' | '|'))
        {
            continue;
        }
        let norm = s.to_ascii_lowercase();
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

fn parse_type_kind(value: &str) -> Option<TypeFilter> {
    match value.trim().to_ascii_lowercase().as_str() {
        "dir" | "folder" => Some(TypeFilter::Dir),
        "file" => Some(TypeFilter::File),
        "app" => Some(TypeFilter::Category(FileCategory::App)),
        "doc" | "document" => Some(TypeFilter::Category(FileCategory::Document)),
        "img" | "image" => Some(TypeFilter::Category(FileCategory::Image)),
        "video" => Some(TypeFilter::Category(FileCategory::Video)),
        "audio" => Some(TypeFilter::Category(FileCategory::Audio)),
        "code" => Some(TypeFilter::Category(FileCategory::Code)),
        "archive" => Some(TypeFilter::Category(FileCategory::Archive)),
        "other" => Some(TypeFilter::Category(FileCategory::Other)),
        _ => None,
    }
}

fn parse_size_filter(value: &str) -> Option<SizeFilter> {
    let s = value.trim();
    let (op, rest) = if let Some(r) = s.strip_prefix(">=") {
        (CompareOp::Ge, r)
    } else if let Some(r) = s.strip_prefix("<=") {
        (CompareOp::Le, r)
    } else if let Some(r) = s.strip_prefix('>') {
        (CompareOp::Gt, r)
    } else if let Some(r) = s.strip_prefix('<') {
        (CompareOp::Lt, r)
    } else if let Some(r) = s.strip_prefix('=') {
        (CompareOp::Eq, r)
    } else {
        (CompareOp::Eq, s)
    };
    let rest = rest.trim();
    let num_end = rest
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit() && *c != '.')
        .map_or(rest.len(), |(i, _)| i);
    let num = &rest[..num_end];
    let unit = rest[num_end..].trim().to_ascii_lowercase();
    if num.is_empty() || num.chars().filter(|c| *c == '.').count() > 1 {
        return None;
    }
    let multiplier: u128 = match unit.as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1u128 << 10,
        "m" | "mb" => 1u128 << 20,
        "g" | "gb" => 1u128 << 30,
        _ => return None,
    };
    let (whole_str, frac_str) = num.split_once('.').unwrap_or((num, ""));
    if whole_str.is_empty() && frac_str.is_empty() {
        return None;
    }
    let whole: u128 = if whole_str.is_empty() {
        0
    } else {
        whole_str.parse().ok()?
    };
    let mut bytes = whole.checked_mul(multiplier)?;
    if !frac_str.is_empty() {
        let frac: u128 = frac_str.parse().ok()?;
        let denom = 10u128.checked_pow(frac_str.len() as u32)?;
        bytes = bytes.checked_add(frac.checked_mul(multiplier)? / denom)?;
    }
    Some(SizeFilter {
        op,
        bytes: u64::try_from(bytes).ok()?,
    })
}

fn parse_date_filter(value: &str) -> Option<DateFilter> {
    let s = value.trim().to_ascii_lowercase();
    match s.as_str() {
        "today" => return Some(DateFilter::Today),
        "yesterday" => return Some(DateFilter::Yesterday),
        _ => {}
    }
    if let Some(num_part) = s.strip_suffix('d') {
        if let Some(days) = parse_relative_count(num_part, 1) {
            return Some(DateFilter::LastDays(days));
        }
        return None;
    }
    if let Some(num_part) = s.strip_suffix('m') {
        if let Some(days) = parse_relative_count(num_part, 30) {
            return Some(DateFilter::LastDays(days));
        }
        return None;
    }
    if let Some(num_part) = s.strip_suffix('y') {
        if let Some(days) = parse_relative_count(num_part, 365) {
            return Some(DateFilter::LastDays(days));
        }
        return None;
    }

    let normalized = s.replace('/', "-");
    if let Some(rest) = normalized.strip_prefix('>') {
        let day_start = parse_day_start_ms(rest)?;
        return Some(DateFilter::Range {
            start_ms: day_start.saturating_add(DAY_MS),
            end_ms: i64::MAX,
        });
    }
    if let Some(rest) = normalized.strip_prefix('<') {
        let day_start = parse_day_start_ms(rest)?;
        return Some(DateFilter::Range {
            start_ms: 0,
            end_ms: day_start,
        });
    }
    if normalized.len() == 4 && normalized.bytes().all(|b| b.is_ascii_digit()) {
        let year: i64 = normalized.parse().ok()?;
        let start_ms = civil_day_ms(year, 1, 1)?;
        let end_ms = civil_day_ms(year + 1, 1, 1)?;
        return Some(DateFilter::Range { start_ms, end_ms });
    }
    let parts: Vec<&str> = normalized.split('-').collect();
    if parts.len() == 2 && parts[0].len() == 4 && parts[1].len() == 2 {
        let year: i64 = parts[0].parse().ok()?;
        let month: u32 = parts[1].parse().ok()?;
        if !(1..=12).contains(&month) {
            return None;
        }
        let start_ms = civil_day_ms(year, month, 1)?;
        let (ny, nm) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        let end_ms = civil_day_ms(ny, nm, 1)?;
        return Some(DateFilter::Range { start_ms, end_ms });
    }
    if let Some(day_start) = parse_day_start_ms(&normalized) {
        return Some(DateFilter::Range {
            start_ms: day_start,
            end_ms: day_start.saturating_add(DAY_MS),
        });
    }
    None
}

fn parse_relative_count(num_part: &str, scale_days: i64) -> Option<i64> {
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = num_part.parse().ok()?;
    if !(1..=100_000).contains(&n) {
        return None;
    }
    n.checked_mul(scale_days).filter(|days| *days <= 36_500_000)
}

fn parse_day_start_ms(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return None;
    }
    if !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let year: i64 = parts[0].parse().ok()?;
    let month: u32 = parts[1].parse().ok()?;
    let day: u32 = parts[2].parse().ok()?;
    civil_day_ms(year, month, day)
}

fn civil_day_ms(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1970..=9998).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if day < 1 || day > max_day {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse (UTC days since 1970-01-01).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let mp = (m + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days.checked_mul(DAY_MS)
}

#[inline]
pub(crate) fn ascii_letter_mask(text: &str) -> u32 {
    text.bytes().fold(0u32, |bits, b| {
        if b.is_ascii_alphabetic() {
            bits | (1u32 << (b.to_ascii_lowercase() - b'a'))
        } else {
            bits
        }
    })
}

/// Allocation-free non-recursive glob matcher for `*` and `?` (ASCII case-insensitive).
/// `?` matches one Unicode scalar value; `*` matches any sequence of characters.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if pi < p.len() && p[pi] == b'?' {
            pi += 1;
            let step = text[ti..].chars().next().map_or(1, |ch| ch.len_utf8());
            ti += step.min(t.len() - ti);
        } else if pi < p.len() && p[pi].eq_ignore_ascii_case(&t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            while star_ti < t.len() && !text.is_char_boundary(star_ti) {
                star_ti += 1;
            }
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}
