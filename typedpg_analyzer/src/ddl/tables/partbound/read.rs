//! How a bound value's text and casts are read: dates and timestamps in
//! any spelling and through casts between the date types, intervals under
//! a type modifier, strings through casts with one — under the settings
//! of the session that reads them ([`Reading`]).

use typedpg_pg_query::ast;

use crate::datetime_input::{self, DateOrder, DatetimeFields, IntervalValue, LiteralZone};
use crate::oid::PgTypeOid;
use crate::pg_catalog::{PgCatalog, oid};

/// The settings a value's text is read under: those of the migration's
/// session for a bound (which the analyzer follows), none for a row an
/// application inserts (its session's are unknown). An unknown setting
/// lets through only what reads alike under every value of it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reading {
    /// DateStyle's field order.
    order: Option<DateOrder>,
    /// The TimeZone's offset, seconds east of UTC, when it has one fixed
    /// offset.
    zone_east: Option<i32>,
    /// Whether IntervalStyle is `sql_standard`.
    sql_standard: Option<bool>,
}

impl Reading {
    /// The migrations' session, as the analyzer follows it.
    pub(crate) fn migration(interp: &PgCatalog) -> Reading {
        use crate::ddl::session::{DateStyle, IntervalStyle};
        let (style, order) = interp.datestyle.get();
        Reading {
            order: (style != DateStyle::Unknown).then_some(order),
            zone_east: crate::tz::Zone::of(&interp.timezone.get()).map(|z| z.at().0),
            sql_standard: match interp.intervalstyle.get() {
                IntervalStyle::Unknown => None,
                style => Some(style == IntervalStyle::SqlStandard),
            },
        }
    }

    /// An application's session: nothing known.
    pub(crate) const UNKNOWN: Reading = Reading {
        order: None,
        zone_east: None,
        sql_standard: None,
    };
}

/// One of the date types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DateKind {
    Date,
    Timestamp,
    TimestampTz,
}

impl DateKind {
    pub(crate) fn of(t: PgTypeOid) -> Option<DateKind> {
        match t {
            oid::DATE => Some(DateKind::Date),
            oid::TIMESTAMP => Some(DateKind::Timestamp),
            oid::TIMESTAMPTZ => Some(DateKind::TimestampTz),
            _ => None,
        }
    }
}

const USECS_PER_DAY: i128 = 86_400_000_000;
const USECS_PER_SEC: i128 = 1_000_000;
/// 1970-01-01, in days since 2000-01-01.
const EPOCH_DAYS: i128 = -10_957;

/// What `date_in` / `timestamp_in` / `timestamptz_in` read `s` as — days,
/// or microseconds (UTC for `timestamptz`) since 2000-01-01, `±infinity` as
/// the extremes —, under `reading`'s DateStyle and TimeZone. `None` when
/// it depends on what isn't known (a setting, the current time, a zone
/// whose offset changed over time) or doesn't read here.
pub(crate) fn date_literal(s: &str, kind: DateKind, reading: Reading) -> Option<i128> {
    let orders: &[DateOrder] = match &reading.order {
        Some(order) => std::slice::from_ref(order),
        None => &[DateOrder::Mdy, DateOrder::Dmy, DateOrder::Ymd],
    };
    let mut value = None;
    for &order in orders {
        let v = date_literal_in(s, kind, order, reading.zone_east)?;
        if value.is_some_and(|w| w != v) {
            return None;
        }
        value = Some(v);
    }
    value
}

fn date_literal_in(
    s: &str,
    kind: DateKind,
    order: DateOrder,
    zone_east: Option<i32>,
) -> Option<i128> {
    let fields = datetime_input::datetime_fields(s, kind != DateKind::Date, order)?;
    let (days, usec, zone) = match fields {
        DatetimeFields::Infinity => return Some(i128::MAX),
        DatetimeFields::NegInfinity => return Some(i128::MIN),
        DatetimeFields::Epoch => {
            return Some(match kind {
                DateKind::Date => EPOCH_DAYS,
                _ => EPOCH_DAYS * USECS_PER_DAY,
            });
        }
        DatetimeFields::Value { days, usec, zone } => (days, usec, zone),
    };
    match kind {
        // date_in and timestamp_in drop the zone.
        DateKind::Date => datetime_input::date_in_range(days).then_some(i128::from(days)),
        DateKind::Timestamp => {
            let t = i128::from(days) * USECS_PER_DAY + i128::from(usec);
            datetime_input::timestamp_in_range(t).then_some(t)
        }
        DateKind::TimestampTz => {
            let local = i128::from(days) * USECS_PER_DAY + i128::from(usec);
            // dt2local(result, -tz): `tz` seconds west.
            let east = match zone {
                LiteralZone::Offset(west) => -west,
                LiteralZone::Session => zone_east?,
                LiteralZone::Named(name) => {
                    crate::tz::Zone::of(&crate::tz::TzSetting::Text(name))?
                        .at()
                        .0
                }
            };
            let t = local - i128::from(east) * USECS_PER_SEC;
            datetime_input::timestamp_in_range(t).then_some(t)
        }
    }
}

/// A value of date type `from` converted to `to` (date_timestamp,
/// timestamp_date, timestamp_timestamptz, …): the ones through
/// `timestamptz` read the session's TimeZone. `±infinity` stays itself.
/// `None` when out of the target's range (an error) or the zone is not
/// known.
pub(crate) fn convert_date(
    from: DateKind,
    to: DateKind,
    v: i128,
    reading: Reading,
) -> Option<i128> {
    use DateKind::*;
    if v == i128::MAX || v == i128::MIN || from == to {
        return Some(v);
    }
    let east = || reading.zone_east.map(|e| i128::from(e) * USECS_PER_SEC);
    let micros = match from {
        Date => v * USECS_PER_DAY,
        Timestamp => v,
        TimestampTz => v + east()?,
    };
    // `micros` is local time now.
    let out = match to {
        Date => micros.div_euclid(USECS_PER_DAY),
        Timestamp => micros,
        TimestampTz => micros - east()?,
    };
    let fits = match to {
        Date => datetime_input::date_in_range(i64::try_from(out).ok()?),
        _ => datetime_input::timestamp_in_range(out),
    };
    fits.then_some(out)
}

/// A constant of a date type: a literal cast to one (`DATE '…'`,
/// `'…'::timestamp(0)`), or a cast between them — its type and value.
pub(crate) fn date_const(
    interp: &PgCatalog,
    v: &ast::Node,
    reading: Reading,
) -> Option<(DateKind, i128)> {
    let ast::Node::TypeCast(tc) = v else {
        return None;
    };
    let (target, typmod) = crate::nonnull::cast_target_typmod(tc, interp)?;
    let kind = DateKind::of(target)?;
    let value = match tc.arg.as_ref()? {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            ast::AConstValue::String(s) => date_literal(&s.sval, kind, reading)?,
            _ => return None,
        },
        arg => {
            let (from, value) = date_const(interp, arg, reading)?;
            convert_date(from, kind, value, reading)?
        }
    };
    Some((kind, round_to(kind, value, typmod)))
}

/// AdjustTimestampForTypmod, for a timestamp kind with a typmod.
pub(crate) fn round_to(kind: DateKind, v: i128, typmod: Option<i32>) -> i128 {
    match (kind, typmod) {
        (DateKind::Timestamp | DateKind::TimestampTz, Some(p)) => {
            datetime_input::round_timestamp(v, p)
        }
        _ => v,
    }
}

/// The interval a bound value is, coerced to the key's `typmod`: an
/// untyped literal read by `interval_in` under it, or a cast (chain) to
/// `interval` adjusted to it.
pub(crate) fn interval_const(
    interp: &PgCatalog,
    v: &ast::Node,
    typmod: Option<i32>,
    reading: Reading,
) -> Option<IntervalValue> {
    match v {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            ast::AConstValue::String(s) => interval_text(&s.sval, typmod, reading),
            _ => None,
        },
        ast::Node::TypeCast(tc) => {
            let (target, cast_typmod) = crate::nonnull::cast_target_typmod(tc, interp)?;
            if target != super::INTERVAL {
                return None;
            }
            let value = interval_const(interp, tc.arg.as_ref()?, cast_typmod, reading)?;
            datetime_input::adjust_interval(value, typmod)
        }
        _ => None,
    }
}

/// What `interval_in` reads `s` as under `typmod`, in `reading`'s
/// IntervalStyle (when unknown, only what both styles read alike).
pub(crate) fn interval_text(
    s: &str,
    typmod: Option<i32>,
    reading: Reading,
) -> Option<IntervalValue> {
    let styles: &[bool] = match &reading.sql_standard {
        Some(style) => std::slice::from_ref(style),
        None => &[false, true],
    };
    let mut value = None;
    for &style in styles {
        let v = datetime_input::interval_typmod_value(s, typmod, style)?;
        if value.is_some_and(|w| w != v) {
            return None;
        }
        value = Some(v);
    }
    value
}

/// A string constant through casts between the string types, as
/// evaluate_expr computes it: an explicit cast to `varchar(n)` / `char(n)`
/// truncates (and `char(n)` pads), a `char(n)` value cast to `text` /
/// `varchar` loses its trailing blanks (rtrim1). Its type is `None` while
/// it is an untyped literal.
pub(crate) fn string_const(
    interp: &PgCatalog,
    v: &ast::Node,
    key: PgTypeOid,
) -> Option<(Option<PgTypeOid>, String)> {
    match v {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            ast::AConstValue::String(s) => Some((None, s.sval.clone())),
            _ => None,
        },
        ast::Node::TypeCast(tc) => {
            let (target, typmod) = crate::nonnull::cast_target_typmod(tc, interp)?;
            let strings = [oid::TEXT, oid::VARCHAR, oid::BPCHAR];
            if !strings.contains(&target) && target != key {
                return None;
            }
            let (from, s) = string_const(interp, tc.arg.as_ref()?, key)?;
            let texts = [oid::TEXT, oid::VARCHAR];
            let s = match from {
                // An untyped literal read by the target's input function
                // (no typmod: it is applied below), or the same type.
                None => s,
                Some(f) if f == target => s,
                Some(oid::BPCHAR) if texts.contains(&target) => s.trim_end_matches(' ').to_owned(),
                Some(f) if texts.contains(&f) && strings.contains(&target) => s,
                _ => return None,
            };
            let n = match crate::typmod::decode(interp, target, typmod) {
                crate::typmod::DecodedTypmod::Length(n) => usize::try_from(n).ok(),
                _ => None,
            };
            let s = match n {
                Some(n) if target == oid::VARCHAR => s.chars().take(n).collect(),
                Some(n) if target == oid::BPCHAR => {
                    let mut t: String = s.chars().take(n).collect();
                    let len = t.chars().count();
                    t.extend(std::iter::repeat_n(' ', n - len));
                    t
                }
                Some(_) => return None,
                None => s,
            };
            Some((Some(target), s))
        }
        _ => None,
    }
}
