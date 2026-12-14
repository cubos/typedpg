//! `numeric` bound values of any size and scale, in numeric_cmp's order.

use std::cmp::Ordering;

/// A `numeric` value in numeric_cmp's order: NaN above +Infinity, and
/// equal whatever the display scale (`1.0` = `1.00`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NumericKey {
    NegInfinity,
    /// `±digits × 10^exp`: `digits` without leading or trailing zeros (so
    /// one value has one form), empty for zero (which is never negative).
    Finite {
        negative: bool,
        digits: String,
        exp: i64,
    },
    Infinity,
    NaN,
}

impl NumericKey {
    /// The value of a `numeric` constant's text (`numeric_in`): decimal
    /// with an optional exponent, or a `0x` / `0o` / `0b` integer, `_`
    /// between digits. `None` for what doesn't read.
    pub(crate) fn parse(raw: &str) -> Option<NumericKey> {
        let t = raw.trim_matches(|c: char| c.is_ascii_whitespace());
        let (negative, unsigned) = match t.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, t.strip_prefix('+').unwrap_or(t)),
        };
        match unsigned.to_ascii_lowercase().as_str() {
            "nan" if unsigned.len() == t.len() => return Some(NumericKey::NaN),
            "inf" | "infinity" if negative => return Some(NumericKey::NegInfinity),
            "inf" | "infinity" => return Some(NumericKey::Infinity),
            _ => {}
        }
        let unsigned: String = unsigned.chars().filter(|&c| c != '_').collect();
        let b = unsigned.as_bytes();
        if b.len() > 2 && b[0] == b'0' && matches!(b[1] | 0x20, b'x' | b'o' | b'b') {
            let radix = match b[1] | 0x20 {
                b'x' => 16,
                b'o' => 8,
                _ => 2,
            };
            let mut value: u128 = 0;
            for c in unsigned[2..].chars() {
                value = value
                    .checked_mul(radix)?
                    .checked_add(u128::from(c.to_digit(radix as u32)?))?;
            }
            return Some(Self::finite(negative, value.to_string(), 0));
        }
        let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
            Some((m, e)) => (m, e.parse::<i64>().ok()?),
            None => (unsigned.as_str(), 0),
        };
        let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        if !int_part
            .bytes()
            .chain(frac_part.bytes())
            .all(|c| c.is_ascii_digit())
        {
            return None;
        }
        let exp = exponent.checked_sub(i64::try_from(frac_part.len()).ok()?)?;
        Some(Self::finite(
            negative,
            format!("{int_part}{frac_part}"),
            exp,
        ))
    }

    /// An integer's value.
    pub(crate) fn int(i: i128) -> NumericKey {
        Self::finite(i < 0, i.unsigned_abs().to_string(), 0)
    }

    /// `±digits × 10^exp`, normalized.
    fn finite(negative: bool, digits: String, mut exp: i64) -> NumericKey {
        let lead = digits.trim_start_matches('0');
        let trimmed = lead.trim_end_matches('0');
        exp += (lead.len() - trimmed.len()) as i64;
        if trimmed.is_empty() {
            return NumericKey::Finite {
                negative: false,
                digits: String::new(),
                exp: 0,
            };
        }
        NumericKey::Finite {
            negative,
            digits: trimmed.to_owned(),
            exp,
        }
    }

    pub(crate) fn of(value: &crate::fold::Value) -> Option<NumericKey> {
        match value {
            crate::fold::Value::Int(i, _) => Some(NumericKey::int(*i)),
            crate::fold::Value::Numeric(raw) => NumericKey::parse(raw),
        }
    }

    /// `apply_typmod` / `apply_typmod_special` (numeric.c) under
    /// `numeric(precision, scale)`: rounded (halves away from zero) to
    /// `scale` fractional digits. `None` when it doesn't fit (`numeric
    /// field overflow`, an infinity included).
    pub(crate) fn with_typmod(self, precision: i32, scale: i32) -> Option<NumericKey> {
        let NumericKey::Finite {
            negative,
            digits,
            exp,
        } = self
        else {
            return match self {
                NumericKey::NaN => Some(NumericKey::NaN),
                _ => None,
            };
        };
        let len = digits.len() as i64;
        // The digits at or above 10^-scale.
        let keep = len + exp + i64::from(scale);
        let rounded = if keep >= len {
            Self::finite(negative, digits, exp)
        } else if keep < 0 {
            Self::finite(false, String::new(), 0)
        } else {
            let keep = keep as usize;
            let mut kept: Vec<u8> = digits.as_bytes()[..keep].to_vec();
            if digits.as_bytes()[keep] >= b'5' {
                // Carry through the kept digits.
                let mut i = kept.len();
                loop {
                    if i == 0 {
                        kept.insert(0, b'1');
                        break;
                    }
                    i -= 1;
                    if kept[i] == b'9' {
                        kept[i] = b'0';
                    } else {
                        kept[i] += 1;
                        break;
                    }
                }
            }
            let new_exp = -i64::from(scale);
            Self::finite(negative, String::from_utf8(kept).ok()?, new_exp)
        };
        // The integer digits must fit precision - scale.
        if let NumericKey::Finite { digits, exp, .. } = &rounded
            && !digits.is_empty()
            && digits.len() as i64 + exp > i64::from(precision) - i64::from(scale)
        {
            return None;
        }
        Some(rounded)
    }

    /// numeric_uminus.
    pub(crate) fn negated(self) -> NumericKey {
        match self {
            NumericKey::NegInfinity => NumericKey::Infinity,
            NumericKey::Infinity => NumericKey::NegInfinity,
            NumericKey::NaN => NumericKey::NaN,
            NumericKey::Finite {
                negative,
                digits,
                exp,
            } => Self::finite(!negative && !digits.is_empty(), digits, exp),
        }
    }

    /// numeric_abs.
    pub(crate) fn abs(self) -> NumericKey {
        match self {
            NumericKey::NegInfinity => NumericKey::Infinity,
            NumericKey::Finite { digits, exp, .. } => Self::finite(false, digits, exp),
            other => other,
        }
    }

    /// numeric_int8's rounding (halves away from zero) of a finite value,
    /// when it fits an `i128`.
    pub(crate) fn round_integer(&self) -> Option<i128> {
        let NumericKey::Finite {
            negative,
            digits,
            exp,
        } = self.clone().with_typmod(1000, 0)?
        else {
            return None;
        };
        let mut v: i128 = if digits.is_empty() {
            0
        } else {
            digits.parse().ok()?
        };
        for _ in 0..exp {
            v = v.checked_mul(10)?;
        }
        Some(if negative { -v } else { v })
    }

    /// The value as text `numeric_out` / `float8in` read alike.
    pub(crate) fn to_text(&self) -> String {
        match self {
            NumericKey::NegInfinity => "-Infinity".to_owned(),
            NumericKey::Infinity => "Infinity".to_owned(),
            NumericKey::NaN => "NaN".to_owned(),
            NumericKey::Finite { digits, .. } if digits.is_empty() => "0".to_owned(),
            NumericKey::Finite {
                negative,
                digits,
                exp,
            } => format!("{}{digits}e{exp}", if *negative { "-" } else { "" }),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            NumericKey::NegInfinity => 0,
            NumericKey::Finite { .. } => 1,
            NumericKey::Infinity => 2,
            NumericKey::NaN => 3,
        }
    }

    /// -1, 0 or 1 for a finite value.
    fn sign(negative: bool, digits: &str) -> i8 {
        match (digits.is_empty(), negative) {
            (true, _) => 0,
            (false, true) => -1,
            (false, false) => 1,
        }
    }
}

/// The order of two magnitudes `digits × 10^exp` (both nonzero).
fn cmp_magnitude(a: &str, ea: i64, b: &str, eb: i64) -> Ordering {
    // The position of the leading digit decides, then the digits from it
    // (without trailing zeros, a prefix is the smaller).
    (a.len() as i64 + ea)
        .cmp(&(b.len() as i64 + eb))
        .then_with(|| a.cmp(b))
}

impl Ord for NumericKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (
                NumericKey::Finite {
                    negative: na,
                    digits: da,
                    exp: ea,
                },
                NumericKey::Finite {
                    negative: nb,
                    digits: db,
                    exp: eb,
                },
            ) => {
                let (sa, sb) = (Self::sign(*na, da), Self::sign(*nb, db));
                match sa.cmp(&sb) {
                    Ordering::Equal if sa == 0 => Ordering::Equal,
                    Ordering::Equal if sa > 0 => cmp_magnitude(da, *ea, db, *eb),
                    Ordering::Equal => cmp_magnitude(db, *eb, da, *ea),
                    o => o,
                }
            }
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for NumericKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> NumericKey {
        NumericKey::parse(s).unwrap()
    }

    #[test]
    fn values_compare_whatever_their_size_and_scale() {
        assert_eq!(n("1e18"), n("1000000000000000000"));
        assert_eq!(n("1.50"), n("1.5"));
        assert_eq!(n("-0.0"), n("0"));
        assert_eq!(n("0x10"), n("16"));
        assert_eq!(n("1_000"), n("1000"));
        assert_eq!(
            n("0.0000000000000000001"),
            n("1e-19"),
            "past 18 decimal places"
        );
        let ordered = [
            "-Infinity",
            "-1e40",
            "-12",
            "-11.5",
            "-0.001",
            "0",
            "0.0000000000000000000001",
            "0.12",
            "0.123",
            "1",
            "99999999999999999999999",
            "1e40",
            "Infinity",
            "NaN",
        ];
        for pair in ordered.windows(2) {
            assert!(n(pair[0]) < n(pair[1]), "{} < {}", pair[0], pair[1]);
        }
    }

    #[test]
    fn a_typmod_rounds_as_apply_typmod_does() {
        let t = |s: &str, p, sc| n(s).with_typmod(p, sc);
        assert_eq!(t("1.5", 5, 2), Some(n("1.50")));
        assert_eq!(t("1.005", 5, 2), Some(n("1.01")));
        assert_eq!(t("-1.005", 5, 2), Some(n("-1.01")));
        assert_eq!(t("9.995", 5, 2), Some(n("10")));
        assert_eq!(t("999.995", 5, 2), None);
        assert_eq!(t("0.004", 5, 2), Some(n("0")));
        assert_eq!(t("15", 2, -1), Some(n("20")));
        assert_eq!(t("0.012", 2, 3), Some(n("0.012")));
        assert_eq!(t("0.12", 2, 3), None);
        assert_eq!(t("Infinity", 5, 2), None);
        assert_eq!(t("NaN", 5, 2), Some(NumericKey::NaN));
    }
}
