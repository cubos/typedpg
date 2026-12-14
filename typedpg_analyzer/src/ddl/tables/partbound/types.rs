//! Bound values of the built-in types beyond the numeric, date and string
//! families: the simple ones read to an integer in their btree order
//! (`oid`, `xid8`, `pg_lsn`, `money`, `time`, `timetz`, `"char"`), the
//! others compared by equality of their input text only
//! ([`super::Datum::SameInput`]), and arrays of constants.

use typedpg_pg_query::ast;

use super::{Datum, PartKey};
use crate::oid::PgTypeOid;
use crate::pg_catalog::PgCatalog;

/// The built-in types whose values are ordered here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ordered {
    Oid,
    Xid8,
    PgLsn,
    Money,
    Time,
    TimeTz,
    Char,
}

/// The built-in types whose input text, read twice, gives the same value
/// whatever the session: equal texts are equal values (no setting nor
/// catalog state steers their input functions). A type whose input reads
/// a setting (a date range's DateStyle, `regclass`'s search path) is not
/// one.
const SAME_INPUT: &[&str] = &[
    "bytea",
    "inet",
    "cidr",
    "macaddr",
    "macaddr8",
    "bit",
    "varbit",
    "tid",
    "jsonb",
    "tsvector",
    "tsquery",
    "int2vector",
    "oidvector",
    "int4range",
    "int8range",
    "numrange",
    "int4multirange",
    "int8multirange",
    "nummultirange",
];

/// The `pg_catalog` name of type `t`.
fn builtin_name(interp: &PgCatalog, t: PgTypeOid) -> Option<&str> {
    let ty = interp.get_type(t)?;
    (interp.namespace_name(ty.typnamespace) == Some("pg_catalog")).then_some(ty.typname.as_str())
}

pub(super) fn ordered(interp: &PgCatalog, t: PgTypeOid) -> Option<Ordered> {
    Some(match builtin_name(interp, t)? {
        "oid" => Ordered::Oid,
        "xid8" => Ordered::Xid8,
        "pg_lsn" => Ordered::PgLsn,
        "money" => Ordered::Money,
        "time" => Ordered::Time,
        "timetz" => Ordered::TimeTz,
        "char" => Ordered::Char,
        _ => return None,
    })
}

pub(super) fn same_input(interp: &PgCatalog, t: PgTypeOid) -> bool {
    builtin_name(interp, t).is_some_and(|n| SAME_INPUT.contains(&n))
}

/// A literal's text, untyped or cast to the key's own type without a type
/// modifier (a modifier may change the value): what the key type's input
/// function reads. A bit string (`B'101'`) is its digits, with its kind.
fn input_text(interp: &PgCatalog, v: &ast::Node, key: PgTypeOid) -> Option<String> {
    let literal = |n: &ast::Node| match n {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            ast::AConstValue::String(s) => Some(s.sval.clone()),
            ast::AConstValue::BitString(b) => Some(format!("B'{}'", b.bsval)),
            ast::AConstValue::Integer(i) => Some(i.ival.to_string()),
            ast::AConstValue::Float(f) => Some(f.fval.clone()),
            ast::AConstValue::Boolean(_) => None,
        },
        _ => None,
    };
    match v {
        ast::Node::TypeCast(tc)
            if crate::nonnull::cast_target(tc, interp).map(|t| interp.unwrap_domain(t))
                == Some(key) =>
        {
            literal(tc.arg.as_ref()?)
        }
        _ => literal(v),
    }
}

/// An untyped (or key-typed) string literal's text.
fn string_text(interp: &PgCatalog, v: &ast::Node, key: PgTypeOid) -> Option<String> {
    let s = input_text(interp, v, key)?;
    match v {
        ast::Node::AConst(c) if matches!(c.val, Some(ast::AConstValue::String(_))) => Some(s),
        ast::Node::TypeCast(tc) => match tc.arg.as_ref()? {
            ast::Node::AConst(c) if matches!(c.val, Some(ast::AConstValue::String(_))) => Some(s),
            _ => None,
        },
        _ => None,
    }
}

/// The value of a bound of an ordered type, as an integer in its btree
/// order. `zone_east`: the session's TimeZone offset (seconds east), when
/// it is one fixed offset — a `timetz` without a zone reads it.
pub(super) fn ordered_value(
    interp: &PgCatalog,
    v: &ast::Node,
    part_key: &PartKey,
    key: PgTypeOid,
    kind: Ordered,
    zone_east: Option<i32>,
) -> Option<i128> {
    match kind {
        // oidin: an unsigned 32-bit number; an integer constant is cast
        // from int4 / int8 (int8 -> oid checks the range).
        Ordered::Oid => {
            let s = input_text(interp, v, key)?;
            let n: u64 = s.trim().parse().ok()?;
            u32::try_from(n).ok().map(i128::from)
        }
        // xid8in: an unsigned 64-bit number.
        Ordered::Xid8 => {
            let s = string_text(interp, v, key)?;
            s.trim().parse::<u64>().ok().map(i128::from)
        }
        // pg_lsn_in: `X/Y`, two hexadecimal halves.
        Ordered::PgLsn => {
            let s = string_text(interp, v, key)?;
            let (hi, lo) = s.split_once('/')?;
            let digits = |h: &str| {
                (!h.is_empty() && h.len() <= 8 && h.bytes().all(|c| c.is_ascii_hexdigit()))
                    .then(|| u32::from_str_radix(h, 16).ok())
                    .flatten()
            };
            Some(i128::from(digits(hi)?) << 32 | i128::from(digits(lo)?))
        }
        Ordered::Money => money_cents(&string_text(interp, v, key)?),
        // time_in: microseconds since midnight (a zone in the text is
        // dropped); time(p) rounds them.
        Ordered::Time => {
            let s = string_text(interp, v, key)?;
            let t = crate::datetime_input::time_fields(&s, crate::datetime_input::DateOrder::Mdy)?;
            let usec = round_time(t.usec, part_key.typmod)?;
            Some(i128::from(usec))
        }
        // timetz_cmp: the instant (time plus the zone's offset), then the
        // zone (seconds west).
        Ordered::TimeTz => {
            use crate::datetime_input::LiteralZone;
            let s = string_text(interp, v, key)?;
            let t = crate::datetime_input::time_fields(&s, crate::datetime_input::DateOrder::Mdy)?;
            let west = match t.zone {
                LiteralZone::Offset(w) => w,
                LiteralZone::Session => -zone_east?,
                LiteralZone::Named(_) => return None,
            };
            let usec = round_time(t.usec, part_key.typmod)?;
            let instant = i128::from(usec) + i128::from(west) * 1_000_000;
            Some(instant << 32 | (i128::from(west) + (1 << 31)))
        }
        // charin: the first byte (an empty string is 0); `\ooo` is an
        // octal byte.
        Ordered::Char => {
            let s = string_text(interp, v, key)?;
            let b = s.as_bytes();
            if b.len() == 4 && b[0] == b'\\' && b[1..].iter().all(|c| (b'0'..=b'7').contains(c)) {
                let n = u32::from_str_radix(&s[1..], 8).ok()?;
                return Some(i128::from(u8::try_from(n).ok()?));
            }
            Some(i128::from(b.first().copied().unwrap_or(0)))
        }
    }
}

/// AdjustTimeForTypmod: microseconds rounded (halves up) to `typmod`
/// fractional digits. `None` past the end of the day (24:00:00 is valid).
fn round_time(usec: i64, typmod: Option<i32>) -> Option<i64> {
    let usec = match typmod {
        Some(p) if (0..6).contains(&p) => {
            let scale = 10i64.pow(6 - p as u32);
            (usec + scale / 2) / scale * scale
        }
        _ => usec,
    };
    (0..=86_400_000_000).contains(&usec).then_some(usec)
}

/// cash_in under the `C` / `en_US` monetary conventions: an optional sign
/// and `$`, digits (`,` between groups), and at most two decimals — the
/// value in cents. `None` for anything else (another locale may read it
/// otherwise).
fn money_cents(s: &str) -> Option<i128> {
    let t = s.trim();
    let (negative, t) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let t = t.strip_prefix('$').unwrap_or(t);
    let (int_part, frac) = t.split_once('.').unwrap_or((t, ""));
    if int_part.is_empty() || int_part.starts_with(',') || int_part.ends_with(',') {
        return None;
    }
    if !int_part.bytes().all(|c| c.is_ascii_digit() || c == b',')
        || frac.len() > 2
        || !frac.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let digits: String = int_part.chars().filter(|&c| c != ',').collect();
    if digits.len() > 16 {
        return None;
    }
    let whole: i128 = digits.parse().ok()?;
    let cents: i128 = format!("{frac:0<2}").parse().ok()?;
    let v = whole * 100 + cents;
    Some(if negative { -v } else { v })
}

/// A bound of a type compared by its input text only.
pub(super) fn same_input_value(interp: &PgCatalog, v: &ast::Node, key: PgTypeOid) -> Option<Datum> {
    input_text(interp, v, key).map(|s| Datum::SameInput(key, s))
}

/// `ARRAY[…]` of constants for an array key: each element as the element
/// type's key value (`None` when one is NULL or unknown).
pub(super) fn array_value(
    interp: &PgCatalog,
    v: &ast::Node,
    part_key: &PartKey,
    elem: PgTypeOid,
    reading: super::Reading,
) -> Option<Datum> {
    let elements = match v {
        ast::Node::AArrayExpr(a) => &a.elements,
        ast::Node::TypeCast(tc) => match tc.arg.as_ref()? {
            ast::Node::AArrayExpr(a)
                if crate::nonnull::cast_target(tc, interp).map(|t| interp.unwrap_domain(t))
                    == Some(interp.unwrap_domain(part_key.type_oid)) =>
            {
                &a.elements
            }
            _ => return None,
        },
        _ => return None,
    };
    let elem_key = PartKey {
        type_oid: elem,
        name: None,
        collation: part_key.collation,
        code_point_order: part_key.code_point_order,
        opclass: None,
        builtin_order: true,
        strict_attnums: Vec::new(),
        typmod: None,
    };
    let mut out = Vec::new();
    for e in elements {
        let e = e.as_ref()?;
        if matches!(e, ast::Node::AArrayExpr(_)) {
            return None;
        }
        match super::normalize(interp, e, &elem_key, reading) {
            Datum::Opaque => return None,
            d => out.push(d),
        }
    }
    Some(Datum::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_reads_as_cash_in_does_under_c() {
        assert_eq!(money_cents("1.00"), Some(100));
        assert_eq!(money_cents("$1,000.5"), Some(100_050));
        assert_eq!(money_cents("-$0.01"), Some(-1));
        assert_eq!(money_cents("1.005"), None);
        assert_eq!(money_cents("1,00"), Some(10_000));
        assert_eq!(money_cents("abc"), None);
    }

    #[test]
    fn time_rounds_to_its_precision() {
        assert_eq!(round_time(1_500_000, Some(0)), Some(2_000_000));
        assert_eq!(round_time(86_399_999_999, Some(0)), Some(86_400_000_000));
        assert_eq!(round_time(1_234_567, None), Some(1_234_567));
    }
}
