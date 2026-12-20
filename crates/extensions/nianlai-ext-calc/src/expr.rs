//! Tokenizer and Pratt parser for arithmetic expressions.

use crate::decimal::Decimal;

/// Result of evaluating a valid calculator expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalcEvaluation {
    /// Human-readable normalized expression (e.g. `"1280 × 0.85"`).
    pub expression: String,
    /// Exact decimal value before display formatting.
    pub value: Decimal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Number(Decimal, String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
}

impl Token {
    fn starts_value(&self) -> bool {
        matches!(self, Self::Number(..) | Self::LParen)
    }
}

/// Evaluates `raw` if it is a complete arithmetic expression containing at least one operator.
///
/// Returns `None` for empty inputs, bare numbers (like `"2026"`), incomplete trailing operators,
/// non-arithmetic search keywords, division/modulo by zero, or overflow.
pub fn evaluate_expression(raw: &str) -> Option<CalcEvaluation> {
    let normalized = normalize_input(raw);
    let mut trimmed = normalized.trim();
    if let Some(rest) = trimmed.strip_prefix('=') {
        trimmed = rest.trim();
    }
    if let Some(rest) = trimmed.strip_suffix('=') {
        trimmed = rest.trim();
    }
    if trimmed.is_empty() {
        return None;
    }

    let tokens = tokenize(trimmed)?;
    if tokens.is_empty() {
        return None;
    }

    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        saw_operator: false,
        pretty: String::with_capacity(trimmed.len() + 8),
    };
    let value = parser.parse_expr(0)?;
    if parser.pos != tokens.len() || !parser.saw_operator {
        return None;
    }
    Some(CalcEvaluation {
        expression: parser.pretty,
        value,
    })
}

fn normalize_input(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let mapped = match ch {
            '０'..='９' => char::from_u32(ch as u32 - '０' as u32 + '0' as u32).unwrap_or(ch),
            '×' | '·' | '＊' => '*',
            '÷' | '／' => '/',
            '−' | '－' | '–' | '—' => '-',
            '＋' => '+',
            '％' => '%',
            '＝' => '=',
            '（' => '(',
            '）' => ')',
            '，' => ',',
            '．' => '.',
            '＾' => '^',
            other => other,
        };
        out.push(mapped);
    }
    out
}

fn tokenize(input: &str) -> Option<Vec<Token>> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            b'/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            b'%' => {
                tokens.push(Token::Percent);
                i += 1;
            }
            b'^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let (dec, display, next_idx) = parse_number_token(bytes, i)?;
                tokens.push(Token::Number(dec, display));
                i = next_idx;
            }
            _ => return None,
        }
    }

    Some(tokens)
}

fn parse_number_token(bytes: &[u8], start: usize) -> Option<(Decimal, String, usize)> {
    let mut i = start;
    let mut clean = String::new();
    let mut seen_dot = false;
    let mut digit_count_since_comma: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            clean.push(b as char);
            if let Some(count) = digit_count_since_comma.as_mut() {
                *count += 1;
            }
            i += 1;
        } else if b == b'.' && !seen_dot {
            if let Some(count) = digit_count_since_comma
                && count != 3
            {
                return None;
            }
            digit_count_since_comma = None;
            seen_dot = true;
            clean.push('.');
            i += 1;
        } else if b == b',' && !seen_dot && !clean.is_empty() {
            // Only accept commas used strictly as 3-digit thousands separators.
            if let Some(count) = digit_count_since_comma {
                if count != 3 {
                    return None;
                }
            } else if clean.len() > 3 {
                return None;
            }
            digit_count_since_comma = Some(0);
            i += 1;
        } else {
            break;
        }
    }

    if let Some(count) = digit_count_since_comma
        && count != 3
    {
        return None;
    }

    let raw_slice = std::str::from_utf8(&bytes[start..i]).ok()?;
    let dec = Decimal::parse_unsigned(&clean)?;
    Some((dec, raw_slice.to_owned(), i))
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    saw_operator: bool,
    pretty: String,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn parse_expr(&mut self, min_bp: u8) -> Option<Decimal> {
        let tok = self.bump()?.clone();
        let mut lhs = match tok {
            Token::Number(val, display) => {
                self.pretty.push_str(&display);
                val
            }
            Token::Plus => {
                self.saw_operator = true;
                self.pretty.push('+');
                self.parse_expr(25)?
            }
            Token::Minus => {
                self.saw_operator = true;
                self.pretty.push('-');
                // Unary minus binds looser than `^` so `-2^2 == -4`, tighter than `* / %`.
                self.parse_expr(25)?.checked_neg()?
            }
            Token::LParen => {
                self.pretty.push('(');
                let inner = self.parse_expr(0)?;
                if !matches!(self.bump(), Some(Token::RParen)) {
                    return None;
                }
                self.pretty.push(')');
                inner
            }
            _ => return None,
        };

        while let Some(op) = self.peek() {
            // Postfix `%` (divide by 100) when not immediately followed by a value operand.
            if matches!(op, Token::Percent) {
                let next_is_value = self
                    .tokens
                    .get(self.pos + 1)
                    .is_some_and(Token::starts_value);
                if !next_is_value {
                    let l_bp = 35;
                    if l_bp < min_bp {
                        break;
                    }
                    self.bump();
                    self.saw_operator = true;
                    self.pretty.push('%');
                    lhs = lhs.checked_div(Decimal::HUNDRED)?;
                    continue;
                }
            }

            let (l_bp, r_bp, symbol, kind) = match op {
                Token::Plus => (10, 11, " + ", BinOp::Add),
                Token::Minus => (10, 11, " - ", BinOp::Sub),
                Token::Star => (20, 21, " × ", BinOp::Mul),
                Token::Slash => (20, 21, " ÷ ", BinOp::Div),
                Token::Percent => (20, 21, " % ", BinOp::Rem),
                Token::Caret => (31, 30, " ^ ", BinOp::Pow),
                _ => break,
            };

            if l_bp < min_bp {
                break;
            }
            self.bump();
            self.saw_operator = true;
            self.pretty.push_str(symbol);
            let rhs = self.parse_expr(r_bp)?;
            lhs = match kind {
                BinOp::Add => lhs.checked_add(rhs)?,
                BinOp::Sub => lhs.checked_sub(rhs)?,
                BinOp::Mul => lhs.checked_mul(rhs)?,
                BinOp::Div => lhs.checked_div(rhs)?,
                BinOp::Rem => lhs.checked_rem(rhs)?,
                BinOp::Pow => lhs.checked_pow(rhs)?,
            };
        }

        Some(lhs)
    }
}

#[derive(Clone, Copy)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
}
