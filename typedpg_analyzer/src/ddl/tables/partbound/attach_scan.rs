//! Whether `ALTER TABLE … ATTACH PARTITION` scans the table it attaches.
//!
//! PostgreSQL skips the scan when the table's own constraints imply the
//! partition constraint (`QueuePartitionConstraintValidation` →
//! `PartConstraintImpliedByRelConstraint`, src/backend/commands/tablecmds.c):
//! the constraint is built from the bound (`get_qual_for_list` /
//! `get_qual_for_range`, src/backend/partitioning/partbounds.c), with the
//! parent's own partition constraint appended when the parent is itself a
//! partition, and proven with `predicate_implied_by(…, weak = true)`
//! (src/backend/optimizer/util/predtest.c) from the table's validated
//! `CHECK` constraints and an `IS NOT NULL` test for each column with a
//! valid NOT NULL constraint. A partitioned table whose constraints don't
//! imply it has each of its partitions checked the same way.
//!
//! This module rebuilds the partition constraint and runs a faithful subset
//! of predtest: the `AND` / `OR` recursion, `equal()` atoms, `x IS NOT NULL`
//! and `x IS NULL` tests, and the btree implication of `key op constant`
//! comparisons (`<`, `<=`, `=`, `<>`, `>=`, `>`), an `IN` list or `= ANY
//! (ARRAY […])` (up to predtest's 100 elements) being an `OR` of
//! equalities, a longer one an opaque atom proven only by an identical one,
//! and `BETWEEN` an `AND`. The `CHECK` is read as eval_const_expressions
//! leaves it: `NOT` pushed down (negate_clause), a cast of the column to
//! its own type dropped, operators over integer constants folded; a column may be qualified with its relation's name. Constants compare across types where predtest's
//! test operator is immutable and the analyzer compares them exactly: the
//! integer types among themselves, `date` against `timestamp`, and an
//! integer constant folded into a `numeric` or `float8` key's type. A
//! boolean key's `b = true` / `b <> true` is folded to `b` / `NOT b` on
//! both sides, as eval_const_expressions does before the proof. Whatever it
//! can't model —
//! an expression key, a key whose operator class or collation differs from
//! the column's, a constant it can't order (strings under a collation that
//! doesn't order by code point: the analyzer has no libc / ICU
//! comparison), a hash bound, a default partition next to a list of more
//! than 100 values — is not proven, so the attach is taken to scan.
//!
//! A default partition's constraint is the negation of its siblings', with
//! its `NOT` pushed down; adding a partition next to an existing default
//! scans the default unless its constraints imply the negation of the new
//! partition's constraint ([`default_partition_scans`]).

use std::cmp::Ordering;

use typedpg_pg_query::ast::{self, AExprKind, BoolExprType, NullTestType, PartitionBoundSpec};

use super::{
    Bound, Datum, NumericKey, PartKey, PartSpec, RangeDatum, Strategy, normalize, orderable,
};
use crate::oid::PgClassOid;
use crate::pg_catalog::{ConType, PgCatalog, RelKind, oid};

/// predtest's `MAX_SAOP_ARRAY_SIZE`: a longer `IN` list / `= ANY (ARRAY…)`
/// is an opaque atom, proven only by an identical one.
const MAX_SAOP_ARRAY_SIZE: usize = 100;

/// Whether attaching `part` to `parent` with `spec` makes PostgreSQL scan
/// `part` (or one of its partitions) to check the bound. `true` whenever
/// the implication can't be shown.
pub(crate) fn attach_scans(
    interp: &PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
    spec: &PartitionBoundSpec,
) -> bool {
    let Some((pspec, bound, raws)) = new_bound(interp, parent, spec) else {
        return true;
    };
    let mut constraint = Vec::new();
    let Some(own) = bound_qual(interp, parent, Some(part), pspec, &bound, &raws) else {
        return true;
    };
    constraint.extend(own);
    // The parent's own partition constraint, and its parent's, …
    let mut child = parent;
    for _ in 0..64 {
        let Some(grandparent) = interp
            .pg_inherits
            .iter()
            .find(|i| i.inhrelid == child)
            .map(|i| i.inhparent)
        else {
            break;
        };
        let (Some(gspec), Some(gbound)) = (
            interp.partition_specs.get(&grandparent),
            interp.partition_bounds.get(&child),
        ) else {
            break;
        };
        let Some(qual) = bound_qual(
            interp,
            grandparent,
            Some(child),
            gspec,
            gbound,
            &Raws::default(),
        ) else {
            return true;
        };
        constraint.extend(qual);
        child = grandparent;
    }
    if constraint.is_empty() {
        return false;
    }
    // The key columns of every level, as the constraint compares them.
    let mut keys: Vec<(&str, &PartKey)> = Vec::new();
    let mut ancestor = Some(parent);
    for _ in 0..64 {
        let Some(relid) = ancestor else {
            break;
        };
        if let Some(spec) = interp.partition_specs.get(&relid) {
            for key in &spec.keys {
                if let Some(name) = &key.name
                    && !keys.iter().any(|(n, _)| n == name)
                {
                    keys.push((name, key));
                }
            }
        }
        ancestor = interp
            .pg_inherits
            .iter()
            .find(|i| i.inhrelid == relid)
            .map(|i| i.inhparent);
    }
    let predicate = Expr::And(constraint);
    !implied_for(interp, part, &predicate, &keys, 0)
}

/// Whether adding a partition of `parent` with the (non-default) bound
/// `spec` — `CREATE TABLE … PARTITION OF` or `ATTACH PARTITION` — makes
/// PostgreSQL scan its default partition `default` for rows the new
/// partition would take (check_default_partition_contents,
/// src/backend/partitioning/partbounds.c): the default's new constraint
/// is the negation of the new partition's alone
/// (get_proposed_default_constraint), and the scan is skipped when the
/// default's validated constraints imply it — or, for a partitioned
/// default, each partition's do. `true` whenever that can't be shown.
pub(crate) fn default_partition_scans(
    interp: &PgCatalog,
    parent: PgClassOid,
    default: PgClassOid,
    spec: &PartitionBoundSpec,
) -> bool {
    if spec.is_default {
        return true;
    }
    let Some((pspec, bound, raws)) = new_bound(interp, parent, spec) else {
        return true;
    };
    let Some(own) = bound_qual(interp, parent, None, pspec, &bound, &raws) else {
        return true;
    };
    if own.is_empty() {
        return true;
    }
    let keys: Vec<(&str, &PartKey)> = pspec
        .keys
        .iter()
        .filter_map(|key| Some((key.name.as_deref()?, key)))
        .collect();
    let predicate = negate(Expr::And(own));
    !implied_for(interp, default, &predicate, &keys, 0)
}

/// The parent's partition spec, `spec` transformed into a bound, and the
/// literal texts of its values.
fn new_bound<'a>(
    interp: &'a PgCatalog,
    parent: PgClassOid,
    spec: &PartitionBoundSpec,
) -> Option<(&'a PartSpec, Bound, Raws)> {
    let pspec = interp.partition_specs.get(&parent)?;
    let bound = super::transform_bound(interp, pspec, spec).ok()?;
    // A list's duplicates are dropped from the bound: its texts only line
    // up with the values without them.
    let raws: Vec<Option<String>> = match (&bound, pspec.keys.first()) {
        (Bound::List(values), Some(key)) if values.len() == spec.listdatums.len() => spec
            .listdatums
            .iter()
            .map(|v| bound_text(interp, v.as_ref(), key))
            .collect(),
        _ => Vec::new(),
    };
    let raw_range = |values: &[Option<ast::Node>]| -> Vec<Option<String>> {
        values
            .iter()
            .zip(&pspec.keys)
            .map(|(v, key)| bound_text(interp, v.as_ref(), key))
            .collect()
    };
    let raws = Raws {
        list: raws,
        lower: raw_range(&spec.lowerdatums),
        upper: raw_range(&spec.upperdatums),
    };
    Some((pspec, bound, raws))
}

/// Whether `relid`'s constraints imply `predicate`, or — for a partitioned
/// table — each partition's do.
fn implied_for(
    interp: &PgCatalog,
    relid: PgClassOid,
    predicate: &Expr,
    keys: &[(&str, &PartKey)],
    depth: usize,
) -> bool {
    if implies(&Expr::And(constraints(interp, relid, keys)), predicate) {
        return true;
    }
    match interp.pg_class.get(&relid).map(|c| c.relkind) {
        Some(RelKind::Partitioned) if depth < 32 => super::inherit::children_of(interp, relid)
            .into_iter()
            .all(|child| implied_for(interp, child, predicate, keys, depth + 1)),
        _ => false,
    }
}

/// The literal text of each bound value, where it is one: two equal texts
/// coerced to one type are equal, even when the analyzer can't compute
/// the value.
#[derive(Default)]
struct Raws {
    list: Vec<Option<String>>,
    lower: Vec<Option<String>>,
    upper: Vec<Option<String>>,
}

/// A predicate or constraint, as predtest sees it.
#[derive(Clone, Debug)]
enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    NotNull(String),
    IsNull(String),
    Cmp(String, Op, Val),
    /// `col = ANY (ARRAY[…])` past [`MAX_SAOP_ARRAY_SIZE`] elements: an
    /// opaque atom predtest proves only by an `equal()` one — the same
    /// values, of the same type, in the same order.
    Saop(String, Vec<Val>),
    /// A boolean column (`b`) or its negation (`NOT b`): what
    /// eval_const_expressions makes of `b = true`, `b <> true`, `NOT b`, ….
    Bool(String, bool),
    /// Anything else: it implies nothing, and nothing implies it.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
    /// `<>`: the negator of the btree equality (predtest's `COMPARE_NE`).
    Ne,
}

impl Op {
    fn from_name(name: &str) -> Option<Op> {
        Some(match name {
            "<" => Op::Lt,
            "<=" => Op::Le,
            "=" => Op::Eq,
            ">=" => Op::Ge,
            ">" => Op::Gt,
            _ => return None,
        })
    }

    /// The operator with its operands swapped (`5 < x` is `x > 5`).
    fn commuted(self) -> Op {
        match self {
            Op::Lt => Op::Gt,
            Op::Le => Op::Ge,
            Op::Eq => Op::Eq,
            Op::Ge => Op::Le,
            Op::Gt => Op::Lt,
            Op::Ne => Op::Ne,
        }
    }

    /// The negator (`get_negator`): `NOT (x < 5)` is `x >= 5`.
    fn negated(self) -> Op {
        match self {
            Op::Lt => Op::Ge,
            Op::Le => Op::Gt,
            Op::Eq => Op::Ne,
            Op::Ge => Op::Lt,
            Op::Gt => Op::Le,
            Op::Ne => Op::Eq,
        }
    }
}

/// `NOT expr` as eval_const_expressions leaves it (negate_clause,
/// src/backend/optimizer/prep/prepqual.c): De Morgan over `AND` / `OR`, a
/// comparison's negator, `IS NULL` and `IS NOT NULL` swapped. What it
/// keeps under an explicit `NOT` is an atom nothing here proves.
fn negate(expr: Expr) -> Expr {
    match expr {
        Expr::And(items) => Expr::Or(items.into_iter().map(negate).collect()),
        Expr::Or(items) => Expr::And(items.into_iter().map(negate).collect()),
        Expr::NotNull(col) => Expr::IsNull(col),
        Expr::IsNull(col) => Expr::NotNull(col),
        Expr::Cmp(col, op, val) => Expr::Cmp(col, op.negated(), val),
        Expr::Bool(col, value) => Expr::Bool(col, !value),
        Expr::Saop(..) | Expr::Other => Expr::Other,
    }
}

/// A constant compared with a key column.
#[derive(Clone, Debug)]
struct Val {
    datum: Datum,
    /// The literal as written, when it is one.
    raw: Option<String>,
    /// The constant is a `date`, its [`Datum::Int`] a count of days, where
    /// the other side may be a `timestamp`'s microseconds: the two compare
    /// across types in the `datetime_ops` family.
    days: bool,
}

/// Microseconds in a day: a `date` is the `timestamp` at its midnight
/// (date2timestamp).
const USECS_PER_DAY: i128 = 86_400_000_000;

impl Val {
    /// A constant of the key's own type.
    fn of_key(interp: &PgCatalog, datum: Datum, raw: Option<String>, key: &PartKey) -> Val {
        Val {
            datum,
            raw,
            days: interp.unwrap_domain(key.type_oid) == oid::DATE,
        }
    }

    /// Their order under the key's comparison, when the analyzer knows it.
    fn cmp(&self, other: &Val) -> Option<Ordering> {
        if self.days != other.days {
            // A date against a timestamp (date_cmp_timestamp): the date
            // at its midnight, ±infinity matching ±infinity.
            let micros = |v: &Val| match v.datum {
                Datum::Int(i) if v.days && i != i128::MAX && i != i128::MIN => {
                    Some(i * USECS_PER_DAY)
                }
                Datum::Int(i) => Some(i),
                _ => None,
            };
            return Some(micros(self)?.cmp(&micros(other)?));
        }
        if orderable(&self.datum)
            && std::mem::discriminant(&self.datum) == std::mem::discriminant(&other.datum)
        {
            return Some(self.datum.cmp(&other.datum));
        }
        if self.datum != Datum::Opaque && self.datum == other.datum {
            return Some(Ordering::Equal);
        }
        match (&self.raw, &other.raw) {
            (Some(a), Some(b)) if a == b => Some(Ordering::Equal),
            _ => None,
        }
    }
}

/// The partition constraint `bound` gives a partition of `parent`, as a
/// list of `AND`ed items: `None` when it can't be modeled.
fn bound_qual(
    interp: &PgCatalog,
    parent: PgClassOid,
    part: Option<PgClassOid>,
    spec: &PartSpec,
    bound: &Bound,
    raws: &Raws,
) -> Option<Vec<Expr>> {
    let column = |key: &PartKey| key.name.clone();
    match bound {
        Bound::Hash { .. } => None,
        Bound::Default => {
            // The negation of every other partition's constraint
            // (get_qual_for_list / get_qual_for_range for a default): nothing
            // to check while there is no other partition. Its NOT is pushed
            // down by eval_const_expressions before the proof.
            let siblings: Vec<&Bound> = super::inherit::children_of(interp, parent)
                .into_iter()
                .filter(|&c| Some(c) != part)
                .filter_map(|c| interp.partition_bounds.get(&c))
                .filter(|b| !matches!(b, Bound::Default))
                .collect();
            if siblings.is_empty() {
                return Some(Vec::new());
            }
            let others = match spec.strategy {
                // The key equals one of the siblings' values (the NULL
                // tested apart, when one of them takes it).
                Strategy::List => {
                    let mut values = Vec::new();
                    for sibling in siblings {
                        let Bound::List(own) = sibling else {
                            return None;
                        };
                        values.extend(own.iter().cloned());
                    }
                    let has_null = values.iter().any(Option::is_none);
                    values.retain(Option::is_some);
                    if has_null {
                        values.push(None);
                    }
                    let list = Bound::List(values);
                    and_or_single(bound_qual(
                        interp,
                        parent,
                        None,
                        spec,
                        &list,
                        &Raws::default(),
                    )?)
                }
                // Every key column IS NOT NULL, and the key within one of
                // the siblings' ranges (each without its own NULL tests).
                Strategy::Range => {
                    let n = spec.keys.len();
                    let mut arms = Vec::new();
                    for sibling in siblings {
                        if !matches!(sibling, Bound::Range { .. }) {
                            return None;
                        }
                        let qual =
                            bound_qual(interp, parent, None, spec, sibling, &Raws::default())?;
                        let rest: Vec<Expr> = qual.into_iter().skip(n).collect();
                        if rest.is_empty() {
                            return None;
                        }
                        arms.push(and_or_single(rest));
                    }
                    let mut items: Vec<Expr> = spec
                        .keys
                        .iter()
                        .map(|key| key.name.clone().map(Expr::NotNull))
                        .collect::<Option<_>>()?;
                    items.push(or_or_single(arms));
                    Expr::And(items)
                }
                Strategy::Hash => return None,
            };
            Some(vec![negate(others)])
        }
        Bound::List(values) => {
            let key = spec.keys.first()?;
            let col = column(key)?;
            let has_null = values.iter().any(Option::is_none);
            let integer_key =
                [oid::INT2, oid::INT4, oid::INT8].contains(&interp.unwrap_domain(key.type_oid));
            let elems: Vec<Expr> = values
                .iter()
                .enumerate()
                .filter_map(|(i, v)| {
                    let datum = v.clone()?;
                    Some(Expr::Cmp(
                        col.clone(),
                        Op::Eq,
                        Val::of_key(interp, datum, raws.list.get(i).cloned().flatten(), key),
                    ))
                })
                .collect();
            let elems = if elems.len() > MAX_SAOP_ARRAY_SIZE {
                // An opaque `= ANY (ARRAY[…])` (the duplicates already
                // dropped, the NULL tested apart): an integer's value is
                // its stored datum; another type's needs the text it was
                // read from, the same text reading to the same datum.
                let vals = elems
                    .into_iter()
                    .map(|e| match e {
                        Expr::Cmp(_, _, val) if integer_key => Some(Val { raw: None, ..val }),
                        Expr::Cmp(_, _, val) if val.raw.is_some() => Some(val),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>();
                vec![vals.map_or(Expr::Other, |vals| Expr::Saop(col.clone(), vals))]
            } else {
                elems
            };
            // One value is an `=` operator (make_partition_op_expr), which
            // eval_const_expressions folds to `b` / `NOT b` for a boolean
            // key; several are a `= ANY (ARRAY[…])`, left as is.
            let elems = match elems.as_slice() {
                [Expr::Cmp(col, Op::Eq, val)] => vec![equality(interp, col, val, key)],
                _ => elems,
            };
            let any = (!elems.is_empty()).then_some(Expr::Or(elems));
            Some(if has_null {
                vec![match any {
                    Some(any) => Expr::Or(vec![Expr::IsNull(col), any]),
                    None => Expr::IsNull(col),
                }]
            } else {
                let mut items = vec![Expr::NotNull(col)];
                items.extend(any);
                items
            })
        }
        Bound::Range { lower, upper } => {
            if spec.strategy != Strategy::Range {
                return None;
            }
            let cols: Vec<String> = spec.keys.iter().map(column).collect::<Option<_>>()?;
            let n = cols.len();
            let value =
                |datums: &[RangeDatum], raws: &[Option<String>], i: usize| match datums.get(i) {
                    Some(RangeDatum::Value(d)) => Some(Val::of_key(
                        interp,
                        d.clone(),
                        raws.get(i).cloned().flatten(),
                        &spec.keys[i],
                    )),
                    _ => None,
                };
            let compare = |j: usize, op: Op, v: &Val| match op {
                Op::Eq => equality(interp, &cols[j], v, &spec.keys[j]),
                _ => Expr::Cmp(cols[j].clone(), op, v.clone()),
            };
            let is_value = |d: Option<&RangeDatum>| matches!(d, Some(RangeDatum::Value(_)));
            // get_range_nulltest: every key column IS NOT NULL.
            let mut items: Vec<Expr> = cols.iter().cloned().map(Expr::NotNull).collect();
            // The leading columns whose lower and upper bounds are equal.
            let mut i = 0;
            while i < n {
                let (Some(lo), Some(hi)) =
                    (value(lower, &raws.lower, i), value(upper, &raws.upper, i))
                else {
                    break;
                };
                // The last column's bounds can't be equal (the range would
                // be empty, which PostgreSQL rejects), even where the
                // analyzer can't compare them.
                if i == n - 1 || lo.cmp(&hi)? != Ordering::Equal {
                    break;
                }
                items.push(compare(i, Op::Eq, &lo));
                i += 1;
            }
            let mut lower_arms = Vec::new();
            let mut upper_arms = Vec::new();
            let (mut need_lower, mut need_upper) = (true, true);
            let mut current = 0;
            while current < n - i {
                let mut lower_args = Vec::new();
                let mut upper_args = Vec::new();
                let mut j = i;
                while j < n {
                    let lo = value(lower, &raws.lower, j);
                    let hi = value(upper, &raws.upper, j);
                    let lower_next = lower.get(j + 1);
                    let upper_next = upper.get(j + 1);
                    if need_lower && let Some(lo) = &lo {
                        let op = if j - i < current {
                            Op::Eq
                        } else if j == n - 1 || matches!(lower_next, Some(RangeDatum::MinValue)) {
                            Op::Ge
                        } else {
                            Op::Gt
                        };
                        lower_args.push(compare(j, op, lo));
                    }
                    if need_upper && let Some(hi) = &hi {
                        let op = if j - i < current {
                            Op::Eq
                        } else if matches!(upper_next, Some(RangeDatum::MaxValue)) {
                            Op::Le
                        } else {
                            Op::Lt
                        };
                        upper_args.push(compare(j, op, hi));
                    }
                    j += 1;
                    if j - i > current {
                        if lo.is_none() || !is_value(lower_next) {
                            need_lower = false;
                        }
                        if hi.is_none() || !is_value(upper_next) {
                            need_upper = false;
                        }
                        break;
                    }
                }
                if !lower_args.is_empty() {
                    lower_arms.push(and_or_single(lower_args));
                }
                if !upper_args.is_empty() {
                    upper_arms.push(and_or_single(upper_args));
                }
                if !need_lower && !need_upper {
                    break;
                }
                current += 1;
            }
            if !lower_arms.is_empty() {
                items.push(or_or_single(lower_arms));
            }
            if !upper_arms.is_empty() {
                items.push(or_or_single(upper_arms));
            }
            Some(items)
        }
    }
}

/// `col = val` as the partition constraint holds it once
/// eval_const_expressions ran: `b` / `NOT b` for a boolean key
/// (simplify_boolean_equality).
fn equality(interp: &PgCatalog, col: &str, val: &Val, key: &PartKey) -> Expr {
    match val.datum {
        Datum::Int(v) if interp.unwrap_domain(key.type_oid) == oid::BOOL => {
            Expr::Bool(col.to_owned(), v != 0)
        }
        _ => Expr::Cmp(col.to_owned(), Op::Eq, val.clone()),
    }
}

fn and_or_single(mut items: Vec<Expr>) -> Expr {
    if items.len() == 1 {
        items.remove(0)
    } else {
        Expr::And(items)
    }
}

fn or_or_single(mut items: Vec<Expr>) -> Expr {
    if items.len() == 1 {
        items.remove(0)
    } else {
        Expr::Or(items)
    }
}

/// What PartConstraintImpliedByRelConstraint proves from: an `IS NOT
/// NULL` test of each column with a valid NOT NULL constraint, and each
/// validated, enforced `CHECK` constraint.
fn constraints(interp: &PgCatalog, relid: PgClassOid, keys: &[(&str, &PartKey)]) -> Vec<Expr> {
    let mut out = Vec::new();
    for attribute in interp.attributes_of(relid) {
        let invalid = interp.pg_constraint.values().any(|c| {
            c.conrelid == relid
                && c.contype == ConType::NotNull
                && c.conkey == [attribute.attnum]
                && !c.convalidated
        });
        if attribute.attnotnull && !invalid {
            out.push(Expr::NotNull(attribute.attname.clone()));
        }
    }
    // The key columns the CHECK constraints can be compared on: the key
    // must order as the column's own comparison does (its type's default
    // btree operator class, under the column's collation).
    let comparable: Vec<(&str, &PartKey)> = keys
        .iter()
        .filter(|(name, key)| {
            interp.attribute_by_name(relid, name).is_some_and(|a| {
                a.atttypid == key.type_oid
                    && a.attcollation == key.collation
                    && key.builtin_order
                    && key.opclass.is_some_and(|oid| {
                        crate::ddl::opclass::opclass_by_oid(interp, oid)
                            .is_some_and(|c| c.opcdefault && c.opcmethod == "btree")
                    })
            })
        })
        .copied()
        .collect();
    let mut checks: Vec<_> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            c.conrelid == relid && c.contype == ConType::Check && c.convalidated && c.conenforced
        })
        .collect();
    checks.sort_by_key(|c| c.oid);
    for check in checks {
        let Some(def) = interp.check_defs.get(&check.oid) else {
            continue;
        };
        let crate::ddl::tables::check_inherit::StoredExpr::Written(expr) = &def.expr else {
            continue;
        };
        let rel = Rel {
            interp,
            relid,
            keys: &comparable,
        };
        out.push(check_expr(&rel, (**expr).as_ref()));
    }
    out
}

/// The relation a `CHECK` is read on: its key columns, and its name for
/// a qualified column reference.
struct Rel<'a> {
    interp: &'a PgCatalog,
    relid: PgClassOid,
    keys: &'a [(&'a str, &'a PartKey)],
}

/// A `CHECK` expression as predtest reads it, once eval_const_expressions
/// ran.
fn check_expr(rel: &Rel<'_>, node: Option<&ast::Node>) -> Expr {
    let interp = rel.interp;
    let Some(node) = node else {
        return Expr::Other;
    };
    match node {
        ast::Node::BoolExpr(b) => {
            let args = || b.args.iter().map(|a| check_expr(rel, a.as_ref())).collect();
            match b.boolop {
                BoolExprType::AndExpr => Expr::And(args()),
                BoolExprType::OrExpr => Expr::Or(args()),
                // eval_const_expressions negates the argument
                // (negate_clause).
                BoolExprType::NotExpr => match b.args.as_slice() {
                    [arg] => negate(check_expr(rel, arg.as_ref())),
                    _ => Expr::Other,
                },
            }
        }
        // A bare boolean key column.
        ast::Node::ColumnRef(_) | ast::Node::TypeCast(_) => match column_name(rel, Some(node)) {
            Some(col)
                if rel.keys.iter().any(|(name, key)| {
                    *name == col && interp.unwrap_domain(key.type_oid) == oid::BOOL
                }) =>
            {
                Expr::Bool(col.to_owned(), true)
            }
            _ => Expr::Other,
        },
        ast::Node::NullTest(t) => match column_name(rel, t.arg.as_ref()) {
            Some(col) if !t.argisrow => match t.nulltesttype {
                NullTestType::IsNotNull => Expr::NotNull(col.to_owned()),
                NullTestType::IsNull => Expr::IsNull(col.to_owned()),
            },
            _ => Expr::Other,
        },
        ast::Node::AExpr(a) => aexpr(rel, a).unwrap_or(Expr::Other),
        _ => Expr::Other,
    }
}

fn aexpr(rel: &Rel<'_>, a: &ast::AExpr) -> Option<Expr> {
    aexpr_named(rel, a, operator_name(&a.name)?)
}

/// [`aexpr`], its operator named `name`.
fn aexpr_named(rel: &Rel<'_>, a: &ast::AExpr, name: &str) -> Option<Expr> {
    let interp = rel.interp;
    let keys = rel.keys;
    let compared = |column: Option<&ast::Node>, value: Option<&ast::Node>, op: Op| {
        let col = column_name(rel, column)?;
        let (_, key) = keys.iter().find(|(name, _)| *name == col)?;
        Some(Expr::Cmp(
            col.to_owned(),
            op,
            check_value(interp, value?, key)?,
        ))
    };
    // `BETWEEN` (named so) is `>= AND <=`; the others name their operator.
    if a.kind == AExprKind::AexprBetween {
        let Some(ast::Node::List(list)) = a.rexpr.as_ref() else {
            return None;
        };
        let [low, high] = list.items.as_slice() else {
            return None;
        };
        return Some(Expr::And(vec![
            compared(a.lexpr.as_ref(), low.as_ref(), Op::Ge)?,
            compared(a.lexpr.as_ref(), high.as_ref(), Op::Le)?,
        ]));
    }
    // A boolean key's `b = true` / `b <> true` (either way round) is folded
    // to `b` / `NOT b` by eval_const_expressions
    // (simplify_boolean_equality).
    let boolean = |e: Expr| match e {
        Expr::Cmp(col, Op::Eq, val) => match val.datum {
            Datum::Int(v)
                if keys.iter().any(|(name, key)| {
                    *name == col && interp.unwrap_domain(key.type_oid) == oid::BOOL
                }) =>
            {
                Expr::Bool(col, v != 0)
            }
            _ => Expr::Cmp(col, Op::Eq, val),
        },
        e => e,
    };
    let binary = |op: Op| {
        compared(a.lexpr.as_ref(), a.rexpr.as_ref(), op)
            .or_else(|| compared(a.rexpr.as_ref(), a.lexpr.as_ref(), op.commuted()))
    };
    if a.kind == AExprKind::AexprOp && name == "<>" {
        // The negator of the btree equality; a boolean key's is folded.
        return Some(negate(boolean(binary(Op::Eq)?)));
    }
    // `NOT IN (…)` is `<> ALL (…)`: the negation of the `IN`.
    if a.kind == AExprKind::AexprIn && name == "<>" {
        return aexpr_named(rel, a, "=").map(negate);
    }
    let op = Op::from_name(name)?;
    match a.kind {
        AExprKind::AexprOp => binary(op).map(boolean),
        AExprKind::AexprIn if op == Op::Eq => {
            let Some(ast::Node::List(list)) = a.rexpr.as_ref() else {
                return None;
            };
            // One value is an `=` operator (transformAExprIn); several are
            // a `= ANY (ARRAY[…])`, which is not folded.
            if let [value] = list.items.as_slice() {
                return compared(a.lexpr.as_ref(), value.as_ref(), Op::Eq).map(boolean);
            }
            if list.items.len() > MAX_SAOP_ARRAY_SIZE {
                return long_list(rel, a.lexpr.as_ref(), &list.items, false);
            }
            equalities(&list.items, |v| compared(a.lexpr.as_ref(), v, Op::Eq))
        }
        AExprKind::AexprOpAny if op == Op::Eq => {
            let Some(ast::Node::AArrayExpr(array)) = a.rexpr.as_ref() else {
                return None;
            };
            if array.elements.len() > MAX_SAOP_ARRAY_SIZE {
                return long_list(rel, a.lexpr.as_ref(), &array.elements, true);
            }
            equalities(&array.elements, |v| compared(a.lexpr.as_ref(), v, Op::Eq))
        }
        _ => None,
    }
}

/// An `IN` list's or array's elements as an `OR` of equalities.
fn equalities(
    elements: &[Option<ast::Node>],
    mut equality: impl FnMut(Option<&ast::Node>) -> Option<Expr>,
) -> Option<Expr> {
    if elements.is_empty() || elements.len() > MAX_SAOP_ARRAY_SIZE {
        return None;
    }
    let arms = elements
        .iter()
        .map(|e| equality(e.as_ref()))
        .collect::<Option<Vec<_>>>()?;
    Some(Expr::Or(arms))
}

/// `col IN (…)` / `col = ANY (ARRAY[…])` past [`MAX_SAOP_ARRAY_SIZE`]
/// elements: the opaque atom [`Expr::Saop`], only where its folded array
/// is the one the bound's would be — every element a non-NULL constant
/// coerced to the key's own type. transformAExprIn coerces the elements to
/// the common type of the column and them (select_common_type): for an
/// integer key, the widest integer type written must be the key's; any
/// other key takes only literals read as its type (untyped, or cast to
/// it), each compared by the text it was read from.
///
/// An `ARRAY[…]` constructor (`array`) is typed by its elements alone
/// (transformArrayExpr), not with the column: `bigint_col = ANY
/// (ARRAY[1, …])` compares through `int84eq` over an `int4[]`, which is no
/// `equal()` to the bound's `int8[]`, and PostgreSQL scans. Its elements'
/// own common type must be the key's, and untyped literals alone make a
/// `text[]` — the key's array only for a `text` key.
fn long_list(
    rel: &Rel<'_>,
    column: Option<&ast::Node>,
    elements: &[Option<ast::Node>],
    array: bool,
) -> Option<Expr> {
    let interp = rel.interp;
    // A cast to a domain changes the IN list's common type: not followed.
    if let Some(ast::Node::TypeCast(tc)) = column {
        let target = crate::ddl::util::resolve_type_name(tc.type_name.as_ref()?, interp)?;
        if interp.unwrap_domain(target) != target {
            return None;
        }
    }
    let col = column_name(rel, column)?;
    let (_, key) = rel.keys.iter().find(|(name, _)| *name == col)?;
    // equal() holds only where both arrays come out of the same type,
    // typmod and collation: a domain key, a key with a typmod
    // (`numeric(10,2)`), a `varchar` / `char(n)` key (compared through
    // its operator class's input type) or a non-default collation make
    // the CHECK's array differ from the bound's, and PostgreSQL scans.
    let base = key.type_oid;
    let attribute = interp.attribute_by_name(rel.relid, col)?;
    if interp.unwrap_domain(base) != base
        || attribute.atttypmod.is_some()
        || [oid::VARCHAR, oid::BPCHAR].contains(&base)
        || key
            .collation
            .is_some_and(|c| c != crate::oid::PgCollationOid::from_raw(100))
    {
        return None;
    }
    let key_int = crate::fold::IntType::of(base);
    // The column takes part in an IN list's common type, not in an
    // array's.
    let mut widest = if array { None } else { key_int };
    let mut vals = Vec::with_capacity(elements.len());
    for element in elements {
        let element = element.as_ref()?;
        let (literal, cast) = match element {
            ast::Node::AConst(c) => (c, None),
            ast::Node::TypeCast(tc) => match tc.arg.as_ref()? {
                ast::Node::AConst(c) => (c, Some(crate::nonnull::cast_target(tc, interp)?)),
                _ => return None,
            },
            _ => return None,
        };
        if literal.isnull {
            return None;
        }
        let val = check_value(interp, element, key)?;
        if key_int.is_some() {
            let written = match (cast, literal.val.as_ref()?) {
                (Some(target), _) => Some(crate::fold::IntType::of(target)?),
                (None, ast::AConstValue::String(_)) => None,
                (None, ast::AConstValue::Integer(_)) => Some(crate::fold::IntType::Int4),
                (None, ast::AConstValue::Float(f)) => {
                    let v = crate::literal_input::parse_pg_integer(&f.fval)?;
                    i64::try_from(v).ok()?;
                    Some(crate::fold::IntType::Int8)
                }
                _ => return None,
            };
            widest = widest.max(written);
            vals.push(Val { raw: None, ..val });
        } else {
            match (cast, literal.val.as_ref()?) {
                (None, ast::AConstValue::String(_)) if !array || base == oid::TEXT => {}
                (Some(target), ast::AConstValue::String(_)) if target == key.type_oid => {}
                _ => return None,
            }
            val.raw.as_ref()?;
            vals.push(val);
        }
    }
    (widest == key_int).then(|| Expr::Saop(col.to_owned(), vals))
}

/// The operator an `A_Expr` names, unqualified or in `pg_catalog` (where
/// the built-in comparisons are).
fn operator_name(name: &[Option<ast::Node>]) -> Option<&str> {
    let names: Vec<&str> = name
        .iter()
        .filter_map(|n| crate::ddl::util::node_string(n.as_ref()))
        .collect();
    match names.as_slice() {
        [op] | ["pg_catalog", op] => Some(op),
        _ => None,
    }
}

/// The column a `CHECK`'s column reference names, as the parser leaves
/// it: `col`, or qualified with the relation's own name (`t.col`,
/// `schema.t.col`), under any casts to the column's own type and type
/// modifier — coerce_type returns the column itself for its own type, and
/// coerce_type_typmod skips a typmod it already has
/// (src/backend/parser/parse_coerce.c). A cast to a domain over that type
/// counts when the planner relabels it away ([`relabels_to`]); a cast to
/// a domain with constraints, or without the column's typmod, leaves a
/// `CoerceToDomain` / `RelabelType` the proof doesn't see through.
fn column_name<'a>(rel: &Rel<'_>, node: Option<&'a ast::Node>) -> Option<&'a str> {
    let interp = rel.interp;
    match node? {
        ast::Node::ColumnRef(c) => {
            let names = c
                .fields
                .iter()
                .map(|f| crate::ddl::util::node_string(f.as_ref()))
                .collect::<Option<Vec<&str>>>()?;
            let class = || interp.pg_class.get(&rel.relid);
            match names.as_slice() {
                [col] => Some(col),
                [table, col] if class()?.relname == *table => Some(col),
                [schema, table, col]
                    if class().is_some_and(|c| {
                        c.relname == *table
                            && interp.namespace_name(c.relnamespace) == Some(*schema)
                    }) =>
                {
                    Some(col)
                }
                _ => None,
            }
        }
        ast::Node::TypeCast(tc) => {
            let col = column_name(rel, tc.arg.as_ref())?;
            let type_name = tc.type_name.as_ref()?;
            if type_name.pct_type || type_name.setof || !type_name.array_bounds.is_empty() {
                return None;
            }
            let target = crate::ddl::util::resolve_type_name(type_name, interp)?;
            let typmod = if type_name.typmods.is_empty() {
                None
            } else {
                Some(crate::typmod::encode(interp, target, type_name).ok()??)
            };
            let attribute = interp.attribute_by_name(rel.relid, col)?;
            let own_type = attribute.atttypid == target && attribute.atttypmod == typmod;
            let relabeled = typmod.is_none()
                && attribute.atttypmod.is_none()
                && relabels_to(interp, target, attribute.atttypid, attribute.attcollation);
            (own_type || relabeled).then_some(col)
        }
        _ => None,
    }
}

/// Whether a cast to `domain` over a column of type `column` (and
/// collation `collation`) is a mere relabel the planner takes away:
/// `eval_const_expressions` turns a `CoerceToDomain` of a domain with no
/// constraints into a `RelabelType`, and `applyRelabelType` drops it over
/// the column when type, typmod and collation all come back to the
/// column's. Every domain of the chain down to `column` must have no
/// constraint (no `CHECK`, valid or not, and no `NOT NULL`) and no typmod;
/// its collation must be the default or the column's (assign_collations
/// lets the column's collation bubble up through a domain without a
/// non-default one). The domains of `pg_catalog` and
/// `information_schema` are left out: the seed keeps no rows of their
/// constraints.
fn relabels_to(
    interp: &PgCatalog,
    domain: crate::oid::PgTypeOid,
    column: crate::oid::PgTypeOid,
    collation: Option<crate::oid::PgCollationOid>,
) -> bool {
    let mut current = domain;
    for _ in 0..32 {
        if current == column {
            return current != domain;
        }
        let Some(t) = interp.pg_type.get(&current) else {
            return false;
        };
        let constrained = t.typnotnull
            || interp
                .domain_constraints
                .get(&current)
                .is_some_and(|c| !c.is_empty());
        if t.typtype != crate::pg_catalog::TypType::Domain
            || constrained
            || t.typtypmod.is_some()
            || t.typcollation.is_some_and(|c| {
                c != crate::oid::PgCollationOid::from_raw(100) && Some(c) != collation
            })
            || matches!(
                interp.namespace_name(t.typnamespace),
                Some("pg_catalog" | "information_schema") | None
            )
        {
            return false;
        }
        let Some(base) = t.typbasetype else {
            return false;
        };
        current = base;
    }
    false
}

/// A constant a `CHECK` compares a key column with, as the key orders it —
/// only when PostgreSQL compares it with the column itself, under an
/// operator of the key's family: an untyped literal (coerced to the
/// column's type), an integer literal for an integer key, or a literal cast
/// to the key's type. A constant that makes PostgreSQL cast the column
/// instead (`int_col >= 1.5` compares numerics) is not one.
///
/// Three casts to another type are read too, where predtest compares the
/// constants exactly: an integer cast for a `numeric` key (no cross-type
/// operator: the constant is coerced to `numeric`, and folded), the same
/// for a `float8` key, and a
/// `timestamp` for a `date` key or a `date` for a `timestamp` key (the
/// immutable cross-type operators of `datetime_ops`; those with
/// `timestamptz` are only stable, which get_btree_test_op refuses).
fn check_value(interp: &PgCatalog, v: &ast::Node, key: &PartKey) -> Option<Val> {
    let base = interp.unwrap_domain(key.type_oid);
    let integer_key = [oid::INT2, oid::INT4, oid::INT8].contains(&base);
    let (literal, cast) = match v {
        ast::Node::AConst(c) if !c.isnull => (c, None),
        ast::Node::TypeCast(tc) => match tc.arg.as_ref() {
            Some(ast::Node::AConst(c)) if !c.isnull => {
                let target =
                    crate::nonnull::cast_target(tc, interp).map(|t| interp.unwrap_domain(t))?;
                (c, Some(target))
            }
            _ => return None,
        },
        ast::Node::AExpr(_) => return folded(interp, v, base),
        _ => return None,
    };
    let integer = |t: crate::oid::PgTypeOid| [oid::INT2, oid::INT4, oid::INT8].contains(&t);
    let integer_value = || match literal.val.as_ref()? {
        ast::AConstValue::Integer(i) => Some(i128::from(i.ival)),
        // An integer literal past int4's range is an int8 constant;
        // one with a fraction or an exponent is numeric.
        ast::AConstValue::Float(f) => f.fval.parse::<i128>().ok(),
        ast::AConstValue::String(s) => crate::literal_input::parse_pg_integer(&s.sval),
        _ => None,
    };
    // A cast to another type is compared with the column as is when both
    // are integers (one btree family); the others modeled are read here.
    if let Some(target) = cast
        && target != base
        && !(integer_key && integer(target))
    {
        // `float8_col >= 1::integer` resolves to float8's own `>=` (float8
        // is its category's preferred type), the integer coerced by
        // int4_float8 / int8_float8 and folded to a float8 constant before
        // the proof.
        if base == oid::FLOAT8 && integer(target) {
            let value = i64::try_from(integer_value()?).ok()?;
            return Some(Val {
                datum: Datum::Float(super::float_key(value as f64)),
                raw: None,
                days: false,
            });
        }
        if base == oid::NUMERIC && integer(target) {
            let value = NumericKey::parse(&integer_value()?.to_string())?;
            return Some(Val {
                datum: Datum::Numeric(value),
                raw: None,
                days: false,
            });
        }
        let ((oid::DATE, oid::TIMESTAMP) | (oid::TIMESTAMP, oid::DATE)) = (base, target) else {
            return None;
        };
        let Some(ast::AConstValue::String(s)) = literal.val.as_ref() else {
            return None;
        };
        let days = target == oid::DATE;
        let value =
            crate::datetime_input::datetime_value(&s.sval, (!days).then_some(false), false)?;
        return Some(Val {
            datum: Datum::Int(value),
            raw: None,
            days,
        });
    }
    let raw = literal_text(Some(v))?;
    if integer_key {
        return Some(Val {
            datum: Datum::Int(integer_value()?),
            raw: Some(raw),
            days: false,
        });
    }
    // Any other key: an untyped literal or one cast to the key's type is
    // read by the type's input function; a numeric constant is compared
    // as a numeric / float key's value, TRUE / FALSE as a boolean key's.
    // The column's type modifier is not
    // applied to a CHECK's constant.
    match literal.val.as_ref()? {
        ast::AConstValue::String(_) => {}
        ast::AConstValue::Integer(_) | ast::AConstValue::Float(_)
            if [oid::NUMERIC, oid::FLOAT4, oid::FLOAT8].contains(&base) && cast.is_none() => {}
        ast::AConstValue::Boolean(_) if base == oid::BOOL => {}
        _ => return None,
    }
    let unmodified = PartKey {
        typmod: None,
        ..key.clone()
    };
    // A datetime literal stored as written because the settings it was
    // read under are unknown (the server's default TimeZone, mostly): once
    // this migration has set its own, neither its reading nor the same
    // text in the bound is known to be the CHECK's value.
    let unsettled = crate::ddl::const_output::depends_on_settings(interp, base)
        && interp.timezone.get() != crate::tz::TzSetting::Default
        && matches!(literal.val.as_ref(), Some(ast::AConstValue::String(s))
            if interp.unsettled_datetime_literals.contains(&s.sval));
    if unsettled {
        return Some(Val {
            datum: Datum::Opaque,
            raw: None,
            days: base == oid::DATE,
        });
    }
    Some(Val {
        datum: normalize(interp, v, &unmodified, super::Reading::migration(interp)),
        raw: Some(raw),
        days: base == oid::DATE,
    })
}

/// A bound value's literal text, where the key's input function reads it
/// as written: an untyped literal, or one cast to the key's own type
/// without a type modifier (a cast to another type, or with a modifier,
/// may change the value: `'abc'::varchar(2)` is `ab`).
fn bound_text(interp: &PgCatalog, node: Option<&ast::Node>, key: &PartKey) -> Option<String> {
    if let Some(ast::Node::TypeCast(tc)) = node {
        let target = crate::nonnull::cast_target(tc, interp).map(|t| interp.unwrap_domain(t))?;
        if target != interp.unwrap_domain(key.type_oid) {
            return None;
        }
    }
    literal_text(node)
}

/// An operator over constants (`+1000`, `1000 + 0`, `500 * 4`), as
/// eval_const_expressions folds it before the proof (crate::fold): its
/// value under the rules [`check_value`] applies to a literal of its type.
/// An integer compares with an integer key in one btree family, and is
/// coerced to a `numeric` or `float8` key's type; a `numeric` compares
/// with a `numeric` key only — against an integer key PostgreSQL casts the
/// column instead.
fn folded(interp: &PgCatalog, v: &ast::Node, base: crate::oid::PgTypeOid) -> Option<Val> {
    let Some(value) = crate::fold::fold(Some(v), interp) else {
        // `numeric_add` & co. over constants, which the fold leaves.
        let value = (base == oid::NUMERIC).then(|| numeric_arith(interp, v))??;
        return Some(Val {
            datum: Datum::Numeric(NumericKey::parse(&value.to_text())?),
            raw: None,
            days: false,
        });
    };
    let datum = match (value.ok()?, base) {
        (crate::fold::Value::Int(i, _), oid::INT2 | oid::INT4 | oid::INT8) => Datum::Int(i),
        (crate::fold::Value::Int(i, _), oid::FLOAT8) => {
            Datum::Float(super::float_key(i64::try_from(i).ok()? as f64))
        }
        (crate::fold::Value::Int(i, _), oid::NUMERIC) => {
            Datum::Numeric(NumericKey::parse(&i.to_string())?)
        }
        (crate::fold::Value::Numeric(text), oid::NUMERIC) => {
            Datum::Numeric(NumericKey::parse(&text)?)
        }
        _ => return None,
    };
    Some(Val {
        datum,
        raw: None,
        days: false,
    })
}

/// A constant `+`, `-` or `*` (prefix `+` / `-` too) with a `numeric`
/// side, as `numeric_add`, `numeric_sub`, `numeric_mul`, `numeric_uplus`
/// and `numeric_uminus` compute it exactly — the planner evaluates them
/// before predtest. An integer side is what the fold gives it (an integer
/// overflow fails the statement: `None`). `None` for anything else, a
/// `NaN` or an infinity, or an operator shadowed outside `pg_catalog`.
fn numeric_arith(interp: &PgCatalog, node: &ast::Node) -> Option<crate::decimal::Decimal> {
    use crate::decimal::Decimal;
    match crate::fold::fold(Some(node), interp) {
        Some(Ok(crate::fold::Value::Int(i, _))) => {
            return Some(Decimal::int(i64::try_from(i).ok()?));
        }
        Some(Ok(crate::fold::Value::Numeric(raw))) => {
            return Decimal::parse(raw.trim_matches(|c: char| c.is_ascii_whitespace()));
        }
        Some(Err(_)) => return None,
        None => {}
    }
    let ast::Node::AExpr(e) = node else {
        return None;
    };
    if e.kind != AExprKind::AexprOp {
        return None;
    }
    let names = crate::expr::extract_string_fields(&e.name);
    let op = match names.as_slice() {
        [op] => op.as_str(),
        [schema, op] if schema == "pg_catalog" => op.as_str(),
        _ => return None,
    };
    if !matches!(op, "+" | "-" | "*") || crate::fold::shadowed(op, interp) {
        return None;
    }
    let right = numeric_arith(interp, e.rexpr.as_ref()?)?;
    let Some(left) = e.lexpr.as_ref() else {
        return match op {
            "+" => Some(right),
            "-" => right.checked_neg(),
            _ => None,
        };
    };
    let left = numeric_arith(interp, left)?;
    match op {
        "+" => left.checked_add(right),
        "-" => left.checked_sub(right),
        _ => left.checked_mul(right),
    }
}

/// A literal's text (`'2024-01-01'`, `1000`, `'x'::text`'s `x`), the cast
/// left out.
fn literal_text(node: Option<&ast::Node>) -> Option<String> {
    let constant = match node? {
        ast::Node::AConst(c) => c,
        ast::Node::TypeCast(tc) => match tc.arg.as_ref()? {
            ast::Node::AConst(c) => c,
            _ => return None,
        },
        _ => return None,
    };
    if constant.isnull {
        return None;
    }
    Some(match constant.val.as_ref()? {
        ast::AConstValue::Integer(i) => i.ival.to_string(),
        ast::AConstValue::Float(f) => f.fval.clone(),
        ast::AConstValue::String(s) => s.sval.clone(),
        ast::AConstValue::Boolean(b) => b.boolval.to_string(),
        ast::AConstValue::BitString(b) => b.bsval.clone(),
    })
}

/// predicate_implied_by(predicate, clause, weak = true): whenever `clause`
/// is not false, neither is `predicate`.
fn implies(clause: &Expr, predicate: &Expr) -> bool {
    match (clause, predicate) {
        (_, Expr::And(items)) => {
            items.iter().all(|p| implies(clause, p))
                || matches!(clause, Expr::Or(arms) if !arms.is_empty()
                    && arms.iter().all(|c| implies(c, predicate)))
        }
        (Expr::And(items), _) => {
            items.iter().any(|c| implies(c, predicate))
                || matches!(predicate, Expr::Or(arms) if arms.iter().any(|p| implies(clause, p)))
        }
        (Expr::Or(arms), _) => !arms.is_empty() && arms.iter().all(|c| implies(c, predicate)),
        (_, Expr::Or(arms)) => arms.iter().any(|p| implies(clause, p)),
        (clause, predicate) => atom_implies(clause, predicate),
    }
}

/// predicate_implied_by_simple_clause, for the atoms modeled.
fn atom_implies(clause: &Expr, predicate: &Expr) -> bool {
    match (clause, predicate) {
        (Expr::NotNull(a), Expr::NotNull(b)) | (Expr::IsNull(a), Expr::IsNull(b)) => a == b,
        (Expr::Bool(a, x), Expr::Bool(b, y)) => a == b && x == y,
        // equal(): the same values, in the same order.
        (Expr::Saop(a, xs), Expr::Saop(b, ys)) => {
            a == b
                && xs.len() == ys.len()
                && xs.iter().zip(ys).all(|(x, y)| {
                    x.days == y.days
                        && x.datum != Datum::Opaque
                        && x.datum == y.datum
                        && x.raw == y.raw
                })
        }
        // An `= ANY (ARRAY[…])` element is a `b = true` / `b = false` that
        // was never folded: it implies `b` / `NOT b`.
        (
            Expr::Cmp(
                a,
                Op::Eq,
                Val {
                    datum: Datum::Int(x),
                    ..
                },
            ),
            Expr::Bool(b, y),
        ) => a == b && (*x != 0) == *y,
        (Expr::Cmp(a, clause_op, c), Expr::Cmp(b, pred_op, p)) if a == b => {
            // The clause's values are a subset of the predicate's.
            let Some(order) = c.cmp(p) else {
                return false;
            };
            use Op::*;
            match (pred_op, clause_op) {
                (Eq, Eq) => order == Ordering::Equal,
                (Ge, Eq | Gt | Ge) => order != Ordering::Less,
                (Gt, Eq | Ge) => order == Ordering::Greater,
                (Gt, Gt) => order != Ordering::Less,
                (Le, Eq | Lt | Le) => order != Ordering::Greater,
                (Lt, Eq | Le) => order == Ordering::Less,
                (Lt, Lt) => order != Ordering::Greater,
                // RC_implic_table's `<>` column.
                (Ne, Eq) => order != Ordering::Equal,
                (Ne, Lt) => order != Ordering::Greater,
                (Ne, Le) => order == Ordering::Less,
                (Ne, Ge) => order == Ordering::Greater,
                (Ne, Gt) => order != Ordering::Less,
                (Ne, Ne) => order == Ordering::Equal,
                _ => false,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(i: i128) -> Val {
        Val {
            datum: Datum::Int(i),
            raw: None,
            days: false,
        }
    }

    fn cmp(op: Op, i: i128) -> Expr {
        Expr::Cmp("k".to_owned(), op, int(i))
    }

    #[test]
    fn btree_implication_matches_predtest() {
        use Op::*;
        // (clause, predicate, implied)
        for (clause, predicate, implied) in [
            (cmp(Eq, 5), cmp(Ge, 5), true),
            (cmp(Eq, 5), cmp(Gt, 5), false),
            (cmp(Gt, 5), cmp(Ge, 5), true),
            (cmp(Ge, 5), cmp(Gt, 5), false),
            (cmp(Ge, 6), cmp(Gt, 5), true),
            (cmp(Gt, 0), cmp(Ge, 1000), false),
            (cmp(Lt, 200), cmp(Lt, 200), true),
            (cmp(Le, 199), cmp(Lt, 200), true),
            (cmp(Le, 200), cmp(Lt, 200), false),
            (cmp(Lt, 100), cmp(Le, 100), true),
            (cmp(Ge, 5), cmp(Eq, 5), false),
            (cmp(Lt, 5), cmp(Gt, 1), false),
        ] {
            assert_eq!(
                implies(&clause, &predicate),
                implied,
                "{clause:?} => {predicate:?}"
            );
        }
    }

    #[test]
    fn is_not_null_is_not_weakly_implied_by_a_comparison() {
        let clause = Expr::And(vec![cmp(Op::Ge, 100), cmp(Op::Lt, 200)]);
        let predicate = Expr::And(vec![
            Expr::NotNull("k".to_owned()),
            cmp(Op::Ge, 100),
            cmp(Op::Lt, 200),
        ]);
        assert!(!implies(&clause, &predicate));
        let clause = Expr::And(vec![
            Expr::NotNull("k".to_owned()),
            Expr::And(vec![cmp(Op::Ge, 100), cmp(Op::Lt, 200)]),
        ]);
        assert!(implies(&clause, &predicate));
    }

    #[test]
    fn not_equal_follows_predtest_implication_table() {
        use Op::*;
        for (clause, predicate, implied) in [
            (cmp(Eq, 4), cmp(Ne, 5), true),
            (cmp(Eq, 5), cmp(Ne, 5), false),
            (cmp(Lt, 5), cmp(Ne, 5), true),
            (cmp(Lt, 6), cmp(Ne, 5), false),
            (cmp(Le, 4), cmp(Ne, 5), true),
            (cmp(Le, 5), cmp(Ne, 5), false),
            (cmp(Ge, 6), cmp(Ne, 5), true),
            (cmp(Ge, 5), cmp(Ne, 5), false),
            (cmp(Gt, 5), cmp(Ne, 5), true),
            (cmp(Gt, 4), cmp(Ne, 5), false),
            (cmp(Ne, 5), cmp(Ne, 5), true),
            (cmp(Ne, 5), cmp(Ne, 6), false),
            (cmp(Ne, 5), cmp(Ge, 5), false),
        ] {
            assert_eq!(
                implies(&clause, &predicate),
                implied,
                "{clause:?} => {predicate:?}"
            );
        }
    }

    #[test]
    fn negation_is_pushed_down_as_negate_clause_does() {
        // NOT (k < 1000 OR k >= 2000) is k >= 1000 AND k < 2000.
        let negated = negate(Expr::Or(vec![cmp(Op::Lt, 1000), cmp(Op::Ge, 2000)]));
        let bound = Expr::And(vec![cmp(Op::Ge, 1000), cmp(Op::Lt, 2000)]);
        assert!(implies(&negated, &bound));
        // NOT (k < 1000 AND k >= 2000) is an OR: it proves nothing.
        let negated = negate(Expr::And(vec![cmp(Op::Lt, 1000), cmp(Op::Ge, 2000)]));
        assert!(!implies(&negated, &bound));
        assert!(matches!(
            negate(Expr::IsNull("k".to_owned())),
            Expr::NotNull(_)
        ));
        assert!(matches!(negate(cmp(Op::Eq, 1)), Expr::Cmp(_, Op::Ne, _)));
        assert!(matches!(
            negate(Expr::Bool("b".to_owned(), true)),
            Expr::Bool(_, false)
        ));
        assert!(matches!(
            negate(Expr::Saop("k".to_owned(), vec![int(1)])),
            Expr::Other
        ));
    }

    #[test]
    fn a_long_list_is_proven_only_by_an_identical_one() {
        let saop =
            |values: &[i128]| Expr::Saop("k".to_owned(), values.iter().map(|&v| int(v)).collect());
        let values: Vec<i128> = (1..=101).collect();
        assert!(implies(&saop(&values), &saop(&values)));
        let mut reordered = values.clone();
        reordered.rotate_right(1);
        assert!(!implies(&saop(&reordered), &saop(&values)));
        assert!(!implies(&saop(&values[..100]), &saop(&values)));
        // Its elements prove nothing of an equal list's.
        let or = Expr::Or(values.iter().map(|&v| cmp(Op::Eq, v)).collect());
        assert!(!implies(&or, &saop(&values)));
    }

    #[test]
    fn an_in_list_implies_a_wider_list() {
        let list = |values: &[i128]| Expr::Or(values.iter().map(|&v| cmp(Op::Eq, v)).collect());
        assert!(implies(&list(&[1, 2]), &list(&[1, 2, 3])));
        assert!(!implies(&list(&[1, 4]), &list(&[1, 2, 3])));
    }
}
