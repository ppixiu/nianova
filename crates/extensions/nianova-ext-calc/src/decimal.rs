//! Exact base-10 fixed/scaled decimal arithmetic backed by `i128` (zero binary float error).

const MAX_SCALE: u32 = 28;
const DIV_SCALE: u32 = 18;
const MAX_ABS_EXPONENT: i64 = 1000;

/// Exact decimal value represented as `mantissa * 10^(-scale)`.
///
/// Always kept normalized: zero has `mantissa == 0, scale == 0`, and non-zero
/// values with `scale > 0` never carry trailing decimal zeros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decimal {
    mantissa: i128,
    scale: u32,
}

impl Decimal {
    pub const ZERO: Self = Self {
        mantissa: 0,
        scale: 0,
    };
    pub const ONE: Self = Self {
        mantissa: 1,
        scale: 0,
    };
    pub const HUNDRED: Self = Self {
        mantissa: 100,
        scale: 0,
    };

    /// Parses an unsigned decimal literal without signs or thousands separators.
    pub fn parse_unsigned(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        let mut mantissa: i128 = 0;
        let mut scale: u32 = 0;
        let mut seen_dot = false;
        let mut seen_digit = false;

        for b in raw.bytes() {
            if b == b'.' {
                if seen_dot {
                    return None;
                }
                seen_dot = true;
                continue;
            }
            if !b.is_ascii_digit() {
                return None;
            }
            seen_digit = true;
            let digit = i128::from(b - b'0');
            if seen_dot {
                if scale >= MAX_SCALE {
                    return None;
                }
                scale += 1;
            }
            mantissa = mantissa.checked_mul(10)?.checked_add(digit)?;
        }

        if !seen_digit {
            return None;
        }
        Some(Self::normalize(mantissa, scale))
    }

    pub fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    pub fn checked_neg(self) -> Option<Self> {
        if self.mantissa == 0 {
            return Some(Self::ZERO);
        }
        Some(Self::normalize(self.mantissa.checked_neg()?, self.scale))
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let (a, b, scale) = align(self, rhs)?;
        Some(Self::normalize(a.checked_add(b)?, scale))
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        let (a, b, scale) = align(self, rhs)?;
        Some(Self::normalize(a.checked_sub(b)?, scale))
    }

    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        if self.is_zero() || rhs.is_zero() {
            return Some(Self::ZERO);
        }
        let mantissa = self.mantissa.checked_mul(rhs.mantissa)?;
        let scale = self.scale.checked_add(rhs.scale)?;
        if scale > MAX_SCALE {
            return round_shift_down(mantissa, scale, MAX_SCALE);
        }
        Some(Self::normalize(mantissa, scale))
    }

    pub fn checked_div(self, rhs: Self) -> Option<Self> {
        if rhs.is_zero() {
            return None;
        }
        if self.is_zero() {
            return Some(Self::ZERO);
        }
        let (a, b, _) = align(self, rhs)?;
        let negative = (a < 0) ^ (b < 0);
        let num = a.unsigned_abs();
        let den = b.unsigned_abs();

        let int_part = num / den;
        let mut rem = num % den;
        let mut acc = i128::try_from(int_part).ok()?;
        let mut scale: u32 = 0;

        while rem != 0 && scale < DIV_SCALE {
            let (digit, next_rem) = mul10_divmod(rem, den);
            let Some(next_acc) = acc
                .checked_mul(10)
                .and_then(|v| v.checked_add(digit as i128))
            else {
                break;
            };
            acc = next_acc;
            rem = next_rem;
            scale += 1;
        }

        if rem != 0 {
            let (round_digit, _) = mul10_divmod(rem, den);
            if round_digit >= 5 {
                acc = acc.checked_add(1)?;
            }
        }

        if negative && acc != 0 {
            acc = acc.checked_neg()?;
        }
        Some(Self::normalize(acc, scale))
    }

    pub fn checked_rem(self, rhs: Self) -> Option<Self> {
        if rhs.is_zero() {
            return None;
        }
        let (a, b, scale) = align(self, rhs)?;
        Some(Self::normalize(a.checked_rem(b)?, scale))
    }

    pub fn checked_pow(self, exp: Self) -> Option<Self> {
        if exp.scale != 0 {
            return None;
        }
        let exp_i64 = i64::try_from(exp.mantissa).ok()?;
        if exp_i64.unsigned_abs() > MAX_ABS_EXPONENT as u64 {
            return None;
        }
        if exp_i64 == 0 {
            return Some(Self::ONE);
        }
        if exp_i64 < 0 && self.is_zero() {
            return None;
        }

        let mut remaining = exp_i64.unsigned_abs();
        let mut base = self;
        let mut acc = Self::ONE;
        while remaining > 0 {
            if remaining & 1 == 1 {
                acc = acc.checked_mul(base)?;
            }
            remaining >>= 1;
            if remaining > 0 {
                base = base.checked_mul(base)?;
            }
        }
        if exp_i64 < 0 {
            Self::ONE.checked_div(acc)
        } else {
            Some(acc)
        }
    }

    /// Rounds half-up to `max_precision` decimal places and strips trailing zeros.
    pub fn format(self, max_precision: u32, thousands_sep: bool) -> String {
        let rounded = if self.scale > max_precision {
            round_shift_down(self.mantissa, self.scale, max_precision).unwrap_or(self)
        } else {
            self
        };
        if rounded.mantissa == 0 {
            return "0".to_owned();
        }
        let negative = rounded.mantissa < 0;
        let digits = rounded.mantissa.unsigned_abs().to_string();
        let scale = rounded.scale as usize;

        let (int_raw, frac_raw) = if scale == 0 {
            (digits.as_str(), "")
        } else if digits.len() <= scale {
            let zeros = "0".repeat(scale - digits.len());
            let mut out = String::with_capacity(if negative { 3 } else { 2 } + scale);
            if negative {
                out.push('-');
            }
            out.push_str("0.");
            out.push_str(&zeros);
            out.push_str(&digits);
            return out;
        } else {
            digits.split_at(digits.len() - scale)
        };

        let mut out = String::with_capacity(int_raw.len() + frac_raw.len() + 8);
        if negative {
            out.push('-');
        }
        if thousands_sep && int_raw.len() > 3 {
            let first = int_raw.len() % 3;
            if first > 0 {
                out.push_str(&int_raw[..first]);
                out.push(',');
            }
            for (idx, chunk) in int_raw.as_bytes()[first..].chunks(3).enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(std::str::from_utf8(chunk).expect("ascii digits"));
            }
        } else {
            out.push_str(int_raw);
        }
        if !frac_raw.is_empty() {
            out.push('.');
            out.push_str(frac_raw);
        }
        out
    }

    fn normalize(mut mantissa: i128, mut scale: u32) -> Self {
        if mantissa == 0 {
            return Self::ZERO;
        }
        while scale > 0 && mantissa % 10 == 0 {
            mantissa /= 10;
            scale -= 1;
        }
        Self { mantissa, scale }
    }
}

fn pow10_i128(exp: u32) -> Option<i128> {
    10_i128.checked_pow(exp)
}

fn align(a: Decimal, b: Decimal) -> Option<(i128, i128, u32)> {
    if a.scale == b.scale {
        return Some((a.mantissa, b.mantissa, a.scale));
    }
    if a.scale < b.scale {
        let factor = pow10_i128(b.scale - a.scale)?;
        Some((a.mantissa.checked_mul(factor)?, b.mantissa, b.scale))
    } else {
        let factor = pow10_i128(a.scale - b.scale)?;
        Some((a.mantissa, b.mantissa.checked_mul(factor)?, a.scale))
    }
}

fn round_shift_down(mantissa: i128, from_scale: u32, to_scale: u32) -> Option<Decimal> {
    if from_scale <= to_scale {
        return Some(Decimal::normalize(mantissa, from_scale));
    }
    let drop = from_scale - to_scale;
    let divisor = pow10_i128(drop)?.unsigned_abs();
    let negative = mantissa < 0;
    let abs = mantissa.unsigned_abs();
    let mut q = abs / divisor;
    let r = abs % divisor;
    if r >= divisor / 2 {
        q = q.checked_add(1)?;
    }
    let mut signed = i128::try_from(q).ok()?;
    if negative && signed != 0 {
        signed = signed.checked_neg()?;
    }
    Some(Decimal::normalize(signed, to_scale))
}

/// Computes `((rem * 10) / den, (rem * 10) % den)` for `rem < den` without overflowing `u128`.
fn mul10_divmod(rem: u128, den: u128) -> (u8, u128) {
    debug_assert!(rem < den);
    let mut digit = 0u8;
    let mut cur = 0u128;
    for _ in 0..10 {
        let rem_to_den = den - cur;
        if rem >= rem_to_den {
            cur = rem - rem_to_den;
            digit += 1;
        } else {
            cur += rem;
        }
    }
    (digit, cur)
}
