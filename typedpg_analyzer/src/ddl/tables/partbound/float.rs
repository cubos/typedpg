//! `float4in` / `float8in` (float.c): the text of a float, read as the C
//! library's `strtof` / `strtod` read it — decimal, hexadecimal (`0x10`,
//! `0x1.8p3`), and the infinities and NaN PostgreSQL spells out.

/// The value `float8in` (`single`: `float4in`, widened) reads `s` as.
/// `None` for what doesn't read here or is out of the type's range (an
/// error PostgreSQL raises): an overflow to infinity, an underflow to zero.
pub(crate) fn float_in(s: &str, single: bool) -> Option<f64> {
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace());
    let (negative, unsigned) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let lower = unsigned.to_ascii_lowercase();
    let signed = |x: f64| if negative { -x } else { x };
    match lower.as_str() {
        "nan" => return Some(f64::NAN),
        "inf" | "infinity" => return Some(signed(f64::INFINITY)),
        _ => {}
    }
    let value = match lower.strip_prefix("0x") {
        Some(hex) => hex_float(hex, single)?,
        None => {
            // Rust's parse is correctly rounded, as glibc's strtod /
            // strtof are; keep to the syntax both read.
            if !lower
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'+' | b'-'))
            {
                return None;
            }
            if single {
                f64::from(lower.parse::<f32>().ok()?)
            } else {
                lower.parse::<f64>().ok()?
            }
        }
    };
    if value.is_infinite() {
        return None;
    }
    // A nonzero input read as zero underflowed: PostgreSQL rejects it.
    let mantissa = lower.split(['e', 'p']).next().unwrap_or("");
    let nonzero = mantissa
        .bytes()
        .any(|c| c.is_ascii_hexdigit() && c != b'0' && c != b'x');
    if value == 0.0 && nonzero {
        return None;
    }
    Some(signed(value))
}

/// A hexadecimal float's magnitude (after `0x`): hex digits with an
/// optional point, an optional binary exponent `p±n` — when the digits fit
/// the type's mantissa, so no rounding is involved.
fn hex_float(hex: &str, single: bool) -> Option<f64> {
    let (mantissa, exponent) = match hex.split_once('p') {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (hex, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    let mut m: u128 = 0;
    for c in int_part.chars().chain(frac_part.chars()) {
        m = m
            .checked_mul(16)?
            .checked_add(u128::from(c.to_digit(16)?))?;
    }
    let exp = exponent.checked_sub(4 * i32::try_from(frac_part.len()).ok()?)?;
    if m == 0 {
        return Some(0.0);
    }
    let bits = 128 - m.leading_zeros();
    let (mantissa_bits, min_exp, max_exp) = if single {
        (24, -126, 127)
    } else {
        (53, -1022, 1023)
    };
    // The leading bit's power of two must be a normal one.
    let top = exp.checked_add(bits as i32 - 1)?;
    if bits > mantissa_bits || top < min_exp || top > max_exp {
        return None;
    }
    // Exact: m has at most 53 bits, and the scaling is a power of two.
    let scaled = (m as f64) * 2f64.powi(exp);
    Some(scaled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_strtod_reads() {
        assert_eq!(float_in("0x10", false), Some(16.0));
        assert_eq!(float_in(" 0X1.8p1 ", false), Some(3.0));
        assert_eq!(float_in("-0x.8", false), Some(-0.5));
        assert_eq!(float_in("16", false), Some(16.0));
        assert_eq!(float_in("1.5e2", false), Some(150.0));
        assert_eq!(float_in("-Infinity", false), Some(f64::NEG_INFINITY));
        assert!(float_in("NaN", false).is_some_and(f64::is_nan));
        assert_eq!(float_in("0.1", true), Some(f64::from(0.1f32)));
        assert_eq!(float_in("1e400", false), None);
        assert_eq!(float_in("1e-400", false), None);
        assert_eq!(float_in("1e39", true), None);
        assert_eq!(float_in("0x1p-2000", false), None);
        assert_eq!(float_in("0", false), Some(0.0));
        assert_eq!(float_in("0x0", false), Some(0.0));
        assert_eq!(float_in("abc", false), None);
    }
}
