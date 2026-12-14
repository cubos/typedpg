//! A local evaluator for partition bound expressions: what evaluate_expr
//! computes for an expression of built-in immutable functions and
//! operators over constants — integer and `numeric` arithmetic (through
//! [`crate::fold`]), `abs` / `mod`, `date ± integer`, `date` / `timestamp`
//! ± `interval`, `date - date`, text `||`, and casts between those types.
//!
//! Only functions of `pg_catalog` that are immutable and that nothing
//! outside `pg_catalog` shadows, and operators no other schema defines,
//! are evaluated: a stable or volatile one (`now()`, `random()`, a
//! `timestamptz` conversion) is evaluated by PostgreSQL once, at a time the
//! analyzer can't know. An error the evaluation raises (an overflow, a
//! division by zero) is not modeled here: the value is unknown.

use typedpg_pg_query::ast;

use super::NumericKey;
use super::read::{self, DateKind, Reading};
use crate::datetime_input::IntervalValue;
use crate::fold::IntType;
use crate::pg_catalog::{PgCatalog, oid};

/// A value the evaluator computed, of its type.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Value {
    Int(i128, IntType),
    Numeric(NumericKey),
    /// Days, or microseconds (UTC for `timestamptz`), `±infinity` as the
    /// extremes.
    Date(DateKind, i128),
    Interval(IntervalValue),
    /// A `text` value.
    Text(String),
    /// An untyped literal, its type still to be resolved.
    Unknown(String),
}

const USECS_PER_DAY: i128 = 86_400_000_000;

/// The value of `v`, when the evaluator computes it.
pub(super) fn eval(interp: &PgCatalog, v: &ast::Node, reading: Reading) -> Option<Value> {
    crate::stack::step(|| eval_here(interp, v, reading))
}

fn eval_here(interp: &PgCatalog, v: &ast::Node, reading: Reading) -> Option<Value> {
    match v {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            ast::AConstValue::Integer(i) => Some(Value::Int(i.ival.into(), IntType::Int4)),
            ast::AConstValue::Float(f) => match crate::literal_input::parse_pg_integer(&f.fval) {
                Some(i) if i32::try_from(i).is_ok() => Some(Value::Int(i, IntType::Int4)),
                Some(i) if i64::try_from(i).is_ok() => Some(Value::Int(i, IntType::Int8)),
                _ => NumericKey::parse(&f.fval).map(Value::Numeric),
            },
            ast::AConstValue::String(s) => Some(Value::Unknown(s.sval.clone())),
            _ => None,
        },
        ast::Node::TypeCast(tc) => {
            let (target, typmod) = crate::nonnull::cast_target_typmod(tc, interp)?;
            let arg = eval(interp, tc.arg.as_ref()?, reading)?;
            cast(interp, arg, target, typmod, reading)
        }
        ast::Node::AExpr(e) if e.kind == ast::AExprKind::AexprOp => operator(interp, e, reading),
        ast::Node::FuncCall(fc) => function(interp, fc, reading),
        _ => None,
    }
    .or_else(|| match crate::fold::fold(Some(v), interp)?.ok()? {
        crate::fold::Value::Int(i, t) => Some(Value::Int(i, t)),
        crate::fold::Value::Numeric(raw) => NumericKey::parse(&raw).map(Value::Numeric),
    })
}

/// `value` converted to `target` under `typmod`, as an explicit cast
/// does.
pub(super) fn cast(
    interp: &PgCatalog,
    value: Value,
    target: crate::oid::PgTypeOid,
    typmod: Option<i32>,
    reading: Reading,
) -> Option<Value> {
    if let Some(t) = IntType::of(target) {
        let i = match value {
            Value::Int(i, _) => i,
            Value::Numeric(n) => n.round_integer()?,
            Value::Unknown(s) => crate::literal_input::parse_pg_integer(&s)?,
            _ => return None,
        };
        return int_value(i, t);
    }
    if target == oid::NUMERIC {
        let n = match value {
            Value::Int(i, _) => NumericKey::int(i),
            Value::Numeric(n) => n,
            Value::Unknown(s) => {
                crate::literal_input::validate_numeric(&s).ok()?;
                NumericKey::parse(&s)?
            }
            _ => return None,
        };
        return super::numeric_typmod(interp, n, typmod).map(Value::Numeric);
    }
    if let Some(kind) = DateKind::of(target) {
        let v = match value {
            Value::Unknown(s) => read::date_literal(&s, kind, reading)?,
            Value::Date(from, v) => read::convert_date(from, kind, v, reading)?,
            _ => return None,
        };
        return Some(Value::Date(kind, read::round_to(kind, v, typmod)));
    }
    if target == super::INTERVAL {
        let v = match value {
            Value::Unknown(s) => read::interval_text(&s, typmod, reading)?,
            Value::Interval(v) => crate::datetime_input::adjust_interval(v, typmod)?,
            _ => return None,
        };
        return Some(Value::Interval(v));
    }
    if [oid::TEXT, oid::VARCHAR].contains(&target) && typmod.is_none() {
        return match value {
            Value::Unknown(s) | Value::Text(s) => Some(Value::Text(s)),
            _ => None,
        };
    }
    None
}

/// `i` as integer type `t`, when it fits (else the cast's error).
fn int_value(i: i128, t: IntType) -> Option<Value> {
    let fits = match t {
        IntType::Int2 => i16::try_from(i).is_ok(),
        IntType::Int4 => i32::try_from(i).is_ok(),
        IntType::Int8 => i64::try_from(i).is_ok(),
    };
    fits.then_some(Value::Int(i, t))
}

/// The one or two-word name of a function or operator, unqualified or in
/// `pg_catalog`.
fn builtin_name(names: &[Option<ast::Node>]) -> Option<&str> {
    let names: Vec<&str> = names
        .iter()
        .filter_map(|n| crate::ddl::util::node_string(n.as_ref()))
        .collect();
    match names.as_slice() {
        [n] | ["pg_catalog", n] => Some(n),
        _ => None,
    }
}

/// Whether an operator named `op` exists outside `pg_catalog`.
fn operator_shadowed(interp: &PgCatalog, op: &str) -> bool {
    interp
        .pg_operator
        .values()
        .any(|o| o.oprname == op && interp.namespace_name(o.oprnamespace) != Some("pg_catalog"))
}

fn operator(interp: &PgCatalog, e: &ast::AExpr, reading: Reading) -> Option<Value> {
    let op = builtin_name(&e.name)?;
    if operator_shadowed(interp, op) {
        return None;
    }
    let right = eval(interp, e.rexpr.as_ref()?, reading)?;
    let Some(left) = e.lexpr.as_ref() else {
        // Prefix `-`.
        return match (op, right) {
            ("-", Value::Int(i, t)) => int_value(-i, t),
            ("-", Value::Numeric(n)) => Some(Value::Numeric(n.negated())),
            ("+", v @ (Value::Int(..) | Value::Numeric(_))) => Some(v),
            _ => None,
        };
    };
    let left = eval(interp, left, reading)?;
    use DateKind::Date;
    match (op, left, right) {
        ("+" | "-" | "*" | "/" | "%", Value::Int(a, ta), Value::Int(b, tb)) => {
            let t = ta.max(tb);
            match crate::fold::int_arith(op, a, b, t)?.ok()? {
                crate::fold::Value::Int(i, t) => Some(Value::Int(i, t)),
                crate::fold::Value::Numeric(_) => None,
            }
        }
        // date_pli / integer_pl_date / date_mii.
        ("+", Value::Date(Date, d), Value::Int(i, t))
        | ("+", Value::Int(i, t), Value::Date(Date, d))
            if t != IntType::Int8 =>
        {
            date_plus_days(d, i)
        }
        ("-", Value::Date(Date, d), Value::Int(i, t)) if t != IntType::Int8 => {
            date_plus_days(d, -i)
        }
        // date_mi: the days between, an integer.
        ("-", Value::Date(Date, a), Value::Date(Date, b)) => {
            if [a, b].iter().any(|v| *v == i128::MAX || *v == i128::MIN) {
                return None;
            }
            int_value(a - b, IntType::Int4)
        }
        // date_pl_interval / timestamp_pl_interval (and the commuted and
        // `-` forms): a date reads as the timestamp at its midnight.
        // Those over timestamptz are stable (the TimeZone): not here.
        ("+", Value::Date(k, t), Value::Interval(i))
        | ("+", Value::Interval(i), Value::Date(k, t))
            if k != DateKind::TimestampTz =>
        {
            timestamp_plus(to_timestamp(k, t)?, i, false)
        }
        ("-", Value::Date(k, t), Value::Interval(i)) if k != DateKind::TimestampTz => {
            timestamp_plus(to_timestamp(k, t)?, i, true)
        }
        // textcat over text or untyped strings.
        ("||", Value::Text(a) | Value::Unknown(a), Value::Text(b) | Value::Unknown(b)) => {
            Some(Value::Text(a + &b))
        }
        _ => None,
    }
}

/// A `date` value read as the `timestamp` at its midnight (date2timestamp).
fn to_timestamp(kind: DateKind, v: i128) -> Option<i128> {
    match kind {
        DateKind::Date if v == i128::MAX || v == i128::MIN => Some(v),
        DateKind::Date => Some(v * USECS_PER_DAY),
        DateKind::Timestamp => Some(v),
        DateKind::TimestampTz => None,
    }
}

/// date_pli: `days` days later; out of the date range is an error.
fn date_plus_days(d: i128, days: i128) -> Option<Value> {
    if d == i128::MAX || d == i128::MIN {
        return Some(Value::Date(DateKind::Date, d));
    }
    let r = d + days;
    crate::datetime_input::date_in_range(i64::try_from(r).ok()?)
        .then_some(Value::Date(DateKind::Date, r))
}

/// timestamp_pl_interval (`minus`: timestamp_mi_interval, which adds the
/// negated interval): the months first — the day of the month clamped to
/// the new month's last —, then the days, then the time. An infinite
/// operand is left out.
fn timestamp_plus(t: i128, span: IntervalValue, minus: bool) -> Option<Value> {
    let IntervalValue::Finite(months, days, time) = span else {
        return None;
    };
    if t == i128::MAX || t == i128::MIN {
        return None;
    }
    let (months, days, time) = if minus {
        (
            i128::from(months).checked_neg()?,
            i128::from(days).checked_neg()?,
            i128::from(time).checked_neg()?,
        )
    } else {
        (i128::from(months), i128::from(days), i128::from(time))
    };
    let mut date = t.div_euclid(USECS_PER_DAY);
    let of_day = t.rem_euclid(USECS_PER_DAY);
    if months != 0 {
        let (y, m, d) = crate::datetime_input::j2date(i32::try_from(date + JDATE_2000).ok()?);
        let total = i128::from(y) * 12 + i128::from(m - 1) + months;
        let (y, m) = (
            i32::try_from(total.div_euclid(12)).ok()?,
            (total.rem_euclid(12) + 1) as i32,
        );
        let d = d.min(days_in_month(y, m));
        date = i128::from(crate::datetime_input::date2j(y, m, d)) - JDATE_2000;
    }
    let r = (date + days) * USECS_PER_DAY + of_day + time;
    crate::datetime_input::timestamp_in_range(r).then_some(Value::Date(DateKind::Timestamp, r))
}

/// The Julian day of 2000-01-01 (POSTGRES_EPOCH_JDATE).
const JDATE_2000: i128 = 2_451_545;

fn days_in_month(y: i32, m: i32) -> i32 {
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `abs` and `mod` of `pg_catalog`, when no other schema has a function of
/// that name and every one of `pg_catalog`'s is immutable.
fn function(interp: &PgCatalog, fc: &ast::FuncCall, reading: Reading) -> Option<Value> {
    if fc.agg_star
        || fc.agg_distinct
        || fc.func_variadic
        || fc.over.is_some()
        || fc.agg_filter.is_some()
        || !fc.agg_order.is_empty()
    {
        return None;
    }
    let name = builtin_name(&fc.funcname)?;
    let procs = interp.find_functions(None, name);
    if procs.is_empty()
        || !procs.iter().all(|p| {
            interp.namespace_name(p.pronamespace) == Some("pg_catalog")
                && p.provolatile == crate::pg_catalog::ProVolatile::Immutable
        })
    {
        return None;
    }
    let args: Vec<Value> = fc
        .args
        .iter()
        .map(|a| eval(interp, a.as_ref()?, reading))
        .collect::<Option<_>>()?;
    match (name, args.as_slice()) {
        // int2abs / int4abs / int8abs / numeric_abs.
        ("abs", [Value::Int(i, t)]) => int_value(i.abs(), *t),
        ("abs", [Value::Numeric(n)]) => Some(Value::Numeric(n.clone().abs())),
        // int2mod / int4mod / int8mod.
        ("mod", [Value::Int(a, ta), Value::Int(b, tb)]) => {
            match crate::fold::int_arith("%", *a, *b, (*ta).max(*tb))?.ok()? {
                crate::fold::Value::Int(i, t) => Some(Value::Int(i, t)),
                crate::fold::Value::Numeric(_) => None,
            }
        }
        _ => None,
    }
}
