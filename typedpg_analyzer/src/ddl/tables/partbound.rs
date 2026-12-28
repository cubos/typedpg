//! Partition bounds (`FOR VALUES ...` / `DEFAULT`): PG validates a new
//! partition's bound against the parent's strategy and key types
//! (`transformPartitionBound`) and against the sibling partitions
//! (`check_new_partition_bound`: overlaps, one default partition, hash
//! moduli dividing each other).
//!
//! A bound is a constant expression, evaluated (transformPartitionBoundValue
//! → evaluate_expr) and compared with the key's btree comparison: both by
//! [`crate::eval`]. A value it doesn't know, or can't compare, is
//! [`Datum::Opaque`] and never overlaps, nor bounds an empty range, as far as
//! the analyzer can tell.

use super::*;
use crate::pg_catalog::oid;
use typedpg_pg_query::ast::{self, PartitionBoundSpec};

use crate::eval::{Outcome, Session};
use crate::oid::PgProcOid;
use std::cmp::Ordering;

mod attach_scan;
pub(crate) use attach_scan::attach_scans;

/// A partitioned table's strategy and key (`pg_partitioned_table`).
#[derive(Clone, Debug)]
pub(crate) struct PartSpec {
    strategy: Strategy,
    keys: Vec<PartKey>,
}

impl PartSpec {
    /// `pg_partitioned_table.partstrat` (for the catalog oracle).
    #[cfg(feature = "pg_sanity")]
    pub(crate) fn strategy_char(&self) -> char {
        match self.strategy {
            Strategy::List => 'l',
            Strategy::Range => 'r',
            Strategy::Hash => 'h',
        }
    }

    /// RENAME COLUMN `old` TO `new` of the partitioned table.
    pub(crate) fn rename_key_column(&mut self, old: &str, new: &str) {
        for k in &mut self.keys {
            if k.name.as_deref() == Some(old) {
                k.name = Some(new.to_owned());
            }
        }
    }
}

/// One partition key column or expression.
#[derive(Clone, Debug)]
struct PartKey {
    type_oid: PgTypeOid,
    /// The column name, or `None` for an expression.
    name: Option<String>,
    /// `partcollation`.
    collation: Option<crate::oid::PgCollationOid>,
    /// The key's collation orders strings by code point, so string values
    /// order without a server.
    code_point_order: bool,
    /// `partclass`: the operator class (its family's equality operator is
    /// the key's notion of equality). `None` when the key's type is
    /// unknown to the analyzer.
    opclass: Option<crate::oid::PgOpclassOid>,
    /// The operator class is a built-in one: the key compares as its
    /// type's own comparison does (a user's may order values any way).
    builtin_order: bool,
    /// The attnums of the columns the key is strict in: the key column
    /// itself, or those a key expression is NULL for when they are.
    strict_attnums: Vec<i16>,
    /// A key column's type modifier (`varchar(2)`): a bound value is
    /// coerced to it (transformPartitionBoundValue).
    typmod: Option<i32>,
}

/// The collation a `COLLATE` clause names.
pub(crate) fn collation_clause(
    interp: &PgCatalog,
    names: &[Option<typedpg_pg_query::ast::Node>],
) -> Option<crate::oid::PgCollationOid> {
    let names: Vec<&str> = names
        .iter()
        .filter_map(|n| super::super::util::node_string(n.as_ref()))
        .collect();
    match names.as_slice() {
        [schema, name] => interp.resolve_collation(Some(schema), name),
        [name] => interp.resolve_collation(None, name),
        _ => None,
    }
    .map(|c| c.oid)
}

/// The column names a partition key reads (`partattrs`, and the columns
/// each key expression is strict in), in key order. `None` when `relid`
/// is not a partitioned table.
pub(crate) fn key_column_names(interp: &PgCatalog, relid: PgClassOid) -> Option<Vec<String>> {
    let spec = interp.partition_specs.get(&relid)?;
    let mut names = Vec::new();
    for key in &spec.keys {
        if let Some(name) = &key.name {
            names.push(name.clone());
            continue;
        }
        for &attnum in &key.strict_attnums {
            if let Some(attribute) = interp
                .attributes_of(relid)
                .iter()
                .find(|attribute| attribute.attnum == attnum)
            {
                names.push(attribute.attname.clone());
            }
        }
    }
    Some(names)
}

/// The partition key's collations (`partcollation`), in key order.
/// Each partition key column's operator class (`partclass`), where known
/// (for the catalog oracle).
#[cfg(feature = "pg_sanity")]
pub(crate) fn partition_key_opclasses(
    interp: &PgCatalog,
    relid: PgClassOid,
) -> Vec<crate::oid::PgOpclassOid> {
    interp
        .partition_specs
        .get(&relid)
        .map(|s| s.keys.iter().filter_map(|k| k.opclass).collect())
        .unwrap_or_default()
}

pub(crate) fn partition_key_collations(
    interp: &PgCatalog,
    relid: PgClassOid,
) -> Vec<Option<crate::oid::PgCollationOid>> {
    interp
        .partition_specs
        .get(&relid)
        .map(|s| s.keys.iter().map(|k| k.collation).collect())
        .unwrap_or_default()
}

/// The equality operator of each partition key column (DefineIndex's
/// `ptkey_eqop`): the COMPARE_EQ member of its operator class's
/// (`partclass`) family. `None` where the analyzer can't tell.
pub(crate) fn partition_key_eqops(
    interp: &PgCatalog,
    relid: PgClassOid,
) -> Vec<Option<crate::oid::PgOperatorOid>> {
    let Some(spec) = interp.partition_specs.get(&relid) else {
        return Vec::new();
    };
    spec.keys
        .iter()
        .map(|k| crate::ddl::indexes::index_eq_operator(interp, k.opclass?))
        .collect()
}

/// `text_pattern_ops` / `varchar_pattern_ops` compare strings byte by byte
/// (bttext_pattern_cmp), whatever the collation: code point order for
/// UTF-8. (`bpchar_pattern_ops` also ignores trailing blanks, which the
/// string comparison here doesn't model.)
fn compares_bytes(interp: &PgCatalog, opclass: Option<crate::oid::PgOpclassOid>) -> bool {
    opclass
        .and_then(|oid| crate::ddl::opclass::opclass_by_oid(interp, oid))
        .is_some_and(|c| {
            c.opcmethod == "btree"
                && matches!(
                    c.opcname.as_str(),
                    "text_pattern_ops" | "varchar_pattern_ops"
                )
                && interp.namespace_name(c.opcnamespace) == Some("pg_catalog")
        })
}

/// Whether `opclass` is one of `pg_catalog`'s: it compares as the type's
/// own comparison functions do.
fn builtin_opclass(interp: &PgCatalog, opclass: Option<crate::oid::PgOpclassOid>) -> bool {
    opclass
        .and_then(|oid| crate::ddl::opclass::opclass_by_oid(interp, oid))
        .is_some_and(|c| interp.namespace_name(c.opcnamespace) == Some("pg_catalog"))
}

/// The collations whose order is the strings' code point order: C / POSIX
/// (byte order, which for UTF-8 is code point order), `ucs_basic`, and the
/// builtin provider's `pg_c_utf8` / `pg_unicode_fast`.
pub(crate) fn orders_by_code_point(
    interp: &PgCatalog,
    collation: crate::oid::PgCollationOid,
) -> bool {
    interp.pg_collation.get(&collation).is_some_and(|c| {
        matches!(
            c.collname.as_str(),
            "C" | "POSIX" | "ucs_basic" | "pg_c_utf8" | "pg_unicode_fast"
        ) && interp.namespace_name(c.collnamespace) == Some("pg_catalog")
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Strategy {
    List,
    Range,
    Hash,
}

/// A bound value, as far as the analyzer knows it.
#[derive(Clone, Debug)]
pub(crate) enum Datum {
    Value(Value),
    /// One the analyzer didn't compute, or can't compare: equal to nothing,
    /// ordered against nothing.
    Opaque,
}

/// A value as [`crate::eval`] gives it, and how it compares.
#[derive(Clone, Debug)]
pub(crate) struct Value {
    type_oid: PgTypeOid,
    text: String,
    /// See [`crate::eval::rank`].
    rank: Option<(PgTypeOid, i128)>,
    order: Order,
}

/// How the values of a partition key compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    /// By this btree comparison function.
    By(PgProcOid),
    /// Strings under a collation the analyzer doesn't have: equal when their
    /// bytes are, in an order it can't tell.
    Bytes,
    /// Strings under a nondeterministic one, where different bytes may be
    /// equal too.
    Unsure,
}

impl Value {
    /// The value `text` of type `t`, compared as `key`'s values are.
    /// `None` when the analyzer can't.
    fn of(interp: &PgCatalog, key: &PartKey, t: PgTypeOid, text: String) -> Option<Value> {
        let ty = interp.get_type(t)?;
        if ty.typtype == crate::pg_catalog::TypType::Enum {
            // enum_cmp.
            let place = crate::eval::enum_place(interp, t, &text)?.to_string();
            return Value::ordered(oid::FLOAT4, oid::FLOAT4, place);
        }
        if t == oid::FLOAT4 {
            // (In the order of both.)
            let value = crate::eval::literal(t, Some(&text));
            let wide = crate::eval::conversion(Some(&value), oid::FLOAT8, None, interp);
            return Value::ordered(oid::FLOAT8, oid::FLOAT8, wide.value()?.1);
        }
        if ty.typcollation.is_none() || key.code_point_order {
            let class = key
                .opclass
                .and_then(|oid| crate::ddl::opclass::opclass_by_oid(interp, oid))?;
            return Value::ordered(t, class.opcintype, text);
        }
        let deterministic = key.collation.is_none_or(|c| {
            interp
                .pg_collation
                .get(&c)
                .is_some_and(|c| c.collisdeterministic)
        });
        Some(Value {
            type_oid: t,
            // bpchareq doesn't see trailing blanks.
            text: match t {
                oid::BPCHAR => text.trim_end_matches(' ').to_owned(),
                _ => text,
            },
            rank: None,
            order: if deterministic {
                Order::Bytes
            } else {
                Order::Unsure
            },
        })
    }

    /// The value `text` of type `t`, compared by the operator class of type
    /// `t` or `class`.
    fn ordered(t: PgTypeOid, class: PgTypeOid, text: String) -> Option<Value> {
        let value = Value {
            type_oid: t,
            rank: crate::eval::rank(t, &text),
            order: Order::By(
                crate::eval::comparison(t).or_else(|| crate::eval::comparison(class))?,
            ),
            text,
        };
        // (Every value of a type compares, or none does.)
        (value.cmp(&value) == Some(Ordering::Equal)).then_some(value)
    }

    /// Their order, where the analyzer knows it.
    fn cmp(&self, other: &Value) -> Option<Ordering> {
        let Order::By(proc) = self.order else {
            return (self.equal(other)?).then_some(Ordering::Equal);
        };
        match (self.rank, other.rank) {
            (Some((a, x)), Some((b, y))) if a == b => Some(x.cmp(&y)),
            _ if self.type_oid != other.type_oid => None,
            _ => crate::eval::compare_by(proc, self.type_oid, &self.text, &other.text),
        }
    }

    /// Whether they are equal, where the analyzer knows it.
    fn equal(&self, other: &Value) -> Option<bool> {
        match self.order {
            Order::By(proc) => match self.cmp(other) {
                Some(order) => Some(order.is_eq()),
                None if self.type_oid != other.type_oid => None,
                None => crate::eval::equal_by(proc, self.type_oid, &self.text, &other.text),
            },
            Order::Bytes => Some(self.text == other.text),
            Order::Unsure => (self.text == other.text).then_some(true),
        }
    }
}

impl Datum {
    fn value(&self) -> Option<&Value> {
        match self {
            Datum::Value(v) => Some(v),
            Datum::Opaque => None,
        }
    }

    fn cmp(&self, other: &Datum) -> Option<Ordering> {
        self.value()?.cmp(other.value()?)
    }

    fn equal(&self, other: &Datum) -> Option<bool> {
        self.value()?.equal(other.value()?)
    }

    /// The boolean it is.
    fn as_bool(&self) -> Option<bool> {
        let value = self.value()?;
        (value.type_oid == oid::BOOL).then(|| value.text == "t")
    }
}

/// Whether `list` holds `value` (`None`: NULL), where the analyzer knows it.
fn holds(list: &[Option<Datum>], value: Option<&Datum>) -> Option<bool> {
    let mut known = true;
    for item in list {
        let equal = match (item, value) {
            (Some(a), Some(b)) => a.equal(b),
            // (What an unknown value is may be NULL.)
            (Some(Datum::Opaque), None) | (None, Some(Datum::Opaque)) => None,
            (a, b) => Some(a.is_none() && b.is_none()),
        };
        match equal {
            Some(true) => return Some(true),
            Some(false) => {}
            None => known = false,
        }
    }
    known.then_some(false)
}

#[derive(Clone, Debug)]
pub(crate) enum RangeDatum {
    MinValue,
    Value(Datum),
    MaxValue,
}

/// A partition's bound (`relpartbound`).
#[derive(Clone, Debug)]
pub(crate) enum Bound {
    Default,
    /// `None` is the NULL value.
    List(Vec<Option<Datum>>),
    Range {
        lower: Vec<RangeDatum>,
        upper: Vec<RangeDatum>,
    },
    Hash {
        modulus: i32,
        remainder: i32,
    },
}

/// Record a new partitioned table's strategy and key types
/// (ComputePartitionAttrs).
pub(super) fn record_partition_spec(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    spec: &typedpg_pg_query::ast::PartitionSpec,
) {
    use typedpg_pg_query::ast::PartitionStrategy as Ps;
    let strategy = match spec.strategy {
        Ps::List => Strategy::List,
        Ps::Hash => Strategy::Hash,
        _ => Strategy::Range,
    };
    let am = if strategy == Strategy::Hash {
        "hash"
    } else {
        "btree"
    };
    // ComputePartitionAttrs: the key's operator class, as written or the
    // type's default (its errors were reported when the key was checked).
    let opclass_of = |typ: PgTypeOid, pe: &typedpg_pg_query::ast::PartitionElem| {
        crate::ddl::opclass::resolve_index_opclass(interp, &pe.opclass, typ, am)
            .ok()
            .flatten()
    };
    let mut keys = Vec::new();
    for elem in &spec.part_params {
        let Some(ast::Node::PartitionElem(pe)) = elem.as_ref() else {
            continue;
        };
        // The key's collation: its COLLATE clause, else the column's.
        let explicit = (!pe.collation.is_empty()).then(|| collation_clause(interp, &pe.collation));
        if !pe.name.is_empty() {
            let attr = interp.attribute_by_name(relid, &pe.name);
            let collation = explicit.unwrap_or_else(|| attr.and_then(|a| a.attcollation));
            let type_oid = attr.map_or(crate::pg_catalog::oid::UNKNOWN, |a| a.atttypid);
            let opclass = opclass_of(type_oid, pe);
            keys.push(PartKey {
                type_oid,
                name: Some(pe.name.clone()),
                collation,
                code_point_order: collation.is_some_and(|c| orders_by_code_point(interp, c))
                    || compares_bytes(interp, opclass),
                builtin_order: builtin_opclass(interp, opclass),
                opclass,
                strict_attnums: attr.map(|a| a.attnum).into_iter().collect(),
                typmod: attr.and_then(|a| interp.effective_typmod(a.atttypid, a.atttypmod)),
            });
        } else if pe.expr.is_some() {
            let expr = &pe.expr;
            let (typ, expr_collation) =
                match crate::ddl::volatile::infer_over_relation(interp, relid, expr.as_ref(), None)
                {
                    // The expression's collation (exprCollation), else its
                    // type's default.
                    Some(Ok(t)) => (
                        t.type_oid,
                        t.collation
                            .or_else(|| interp.get_type(t.type_oid).and_then(|ty| ty.typcollation)),
                    ),
                    _ => (crate::pg_catalog::oid::UNKNOWN, None),
                };
            let collation = explicit.unwrap_or(expr_collation);
            let opclass = opclass_of(typ, pe);
            let builtin_order = builtin_opclass(interp, opclass);
            let strict_attnums =
                crate::ddl::volatile::strict_columns_over_relation(interp, relid, expr.as_ref())
                    .iter()
                    .filter_map(|c| interp.attribute_by_name(relid, c).map(|a| a.attnum))
                    .collect();
            keys.push(PartKey {
                type_oid: typ,
                name: None,
                collation,
                code_point_order: collation.is_some_and(|c| orders_by_code_point(interp, c))
                    || compares_bytes(interp, opclass),
                builtin_order,
                opclass,
                strict_attnums,
                typmod: None,
            });
        }
    }
    interp
        .partition_specs
        .insert(relid, PartSpec { strategy, keys });
}

/// Validate `spec` as the bound of partition `part` of `parent` and record
/// it (transformPartitionBound + check_new_partition_bound).
pub(super) fn add_partition_bound(
    interp: &mut PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
    spec: &PartitionBoundSpec,
) -> Result<(), DdlError> {
    let Some(pspec) = interp.partition_specs.get(&parent).cloned() else {
        return Ok(());
    };
    let bound = transform_bound(interp, &pspec, spec)?;
    check_new_bound(interp, parent, part, &bound)?;
    interp.partition_bounds.insert(part, bound);
    Ok(())
}

/// The bound `spec` of a partition of `parent` as the analyzer keeps it
/// (for the catalog oracle, which reads PG's `relpartbound`).
#[cfg(feature = "pg_sanity")]
pub(crate) fn bound_of(
    interp: &PgCatalog,
    parent: PgClassOid,
    spec: &PartitionBoundSpec,
) -> Option<Bound> {
    let pspec = interp.partition_specs.get(&parent)?.clone();
    transform_bound(interp, &pspec, spec).ok()
}

/// Whether two bounds are the same — a value the analyzer can't model
/// (`Datum::Opaque`) is taken to be any value (for the catalog oracle).
#[cfg(feature = "pg_sanity")]
pub(crate) fn same_bound(a: &Bound, b: &Bound) -> bool {
    fn datum(a: &Datum, b: &Datum) -> bool {
        a.equal(b) != Some(false)
    }
    fn range(a: &[RangeDatum], b: &[RangeDatum]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b).all(|(x, y)| match (x, y) {
                (RangeDatum::Value(x), RangeDatum::Value(y)) => datum(x, y),
                _ => std::mem::discriminant(x) == std::mem::discriminant(y),
            })
    }
    match (a, b) {
        (Bound::Default, Bound::Default) => true,
        (Bound::List(x), Bound::List(y)) => {
            // A set of values, in no particular order.
            x.len() == y.len()
                && x.iter().all(|v| {
                    y.iter().any(|w| match (v, w) {
                        (Some(v), Some(w)) => datum(v, w),
                        // An expression the analyzer didn't compute may be
                        // the NULL PostgreSQL stored.
                        (None, None)
                        | (Some(Datum::Opaque), None)
                        | (None, Some(Datum::Opaque)) => true,
                        _ => false,
                    })
                })
        }
        (
            Bound::Range {
                lower: l1,
                upper: u1,
            },
            Bound::Range {
                lower: l2,
                upper: u2,
            },
        ) => range(l1, l2) && range(u1, u2),
        (
            Bound::Hash {
                modulus: m1,
                remainder: r1,
            },
            Bound::Hash {
                modulus: m2,
                remainder: r2,
            },
        ) => m1 == m2 && r1 == r2,
        _ => false,
    }
}

fn transform_bound(
    interp: &PgCatalog,
    pspec: &PartSpec,
    spec: &PartitionBoundSpec,
) -> Result<Bound, DdlError> {
    let invalid = |kind: &str| {
        DdlError::Parse(format!(
            "invalid bound specification for a {kind} partition"
        ))
    };
    if spec.is_default {
        if pspec.strategy == Strategy::Hash {
            return Err(DdlError::Parse(
                "a hash-partitioned table may not have a default partition".into(),
            ));
        }
        return Ok(Bound::Default);
    }
    match pspec.strategy {
        Strategy::Hash => {
            if spec.strategy != "h" {
                return Err(invalid("hash"));
            }
            if spec.modulus < 1 {
                return Err(DdlError::Parse(
                    "modulus for hash partition must be an integer value greater than zero".into(),
                ));
            }
            if spec.remainder < 0 {
                return Err(DdlError::Parse(
                    "remainder for hash partition must be an integer value greater than or \
                     equal to zero"
                        .into(),
                ));
            }
            if spec.remainder >= spec.modulus {
                return Err(DdlError::Parse(
                    "remainder for hash partition must be less than modulus".into(),
                ));
            }
            Ok(Bound::Hash {
                modulus: spec.modulus,
                remainder: spec.remainder,
            })
        }
        Strategy::List => {
            if spec.strategy != "l" {
                return Err(invalid("list"));
            }
            let key = pspec.keys.first().cloned().unwrap_or(PartKey {
                type_oid: crate::pg_catalog::oid::UNKNOWN,
                name: None,
                collation: None,
                code_point_order: false,
                builtin_order: false,
                opclass: None,
                strict_attnums: Vec::new(),
                typmod: None,
            });
            let mut values: Vec<Option<Datum>> = Vec::new();
            for v in &spec.listdatums {
                let d = bound_value(interp, v.as_ref(), &key)?;
                // Duplicates within one list are dropped.
                if holds(&values, d.as_ref()) != Some(true) {
                    values.push(d);
                }
            }
            Ok(Bound::List(values))
        }
        Strategy::Range => {
            if spec.strategy != "r" {
                return Err(invalid("range"));
            }
            if spec.lowerdatums.len() != pspec.keys.len() {
                return Err(DdlError::Parse(
                    "FROM must specify exactly one value per partitioning column".into(),
                ));
            }
            if spec.upperdatums.len() != pspec.keys.len() {
                return Err(DdlError::Parse(
                    "TO must specify exactly one value per partitioning column".into(),
                ));
            }
            let lower = range_datums(interp, &spec.lowerdatums, &pspec.keys)?;
            let upper = range_datums(interp, &spec.upperdatums, &pspec.keys)?;
            Ok(Bound::Range { lower, upper })
        }
    }
}

/// transformPartitionRangeBounds + validateInfiniteBounds.
fn range_datums(
    interp: &PgCatalog,
    values: &[Option<typedpg_pg_query::ast::Node>],
    keys: &[PartKey],
) -> Result<Vec<RangeDatum>, DdlError> {
    let mut out = Vec::new();
    for (v, key) in values.iter().zip(keys) {
        let infinite = match v.as_ref() {
            Some(ast::Node::ColumnRef(cr)) if cr.fields.len() == 1 => {
                match cr
                    .fields
                    .first()
                    .and_then(|n| super::super::util::node_string(n.as_ref()))
                {
                    Some(n) if n.eq_ignore_ascii_case("minvalue") => Some(RangeDatum::MinValue),
                    Some(n) if n.eq_ignore_ascii_case("maxvalue") => Some(RangeDatum::MaxValue),
                    _ => None,
                }
            }
            _ => None,
        };
        let d = match infinite {
            Some(d) => d,
            None => match bound_value(interp, v.as_ref(), key)? {
                Some(d) => RangeDatum::Value(d),
                None => {
                    return Err(DdlError::Parse("cannot specify NULL in range bound".into()));
                }
            },
        };
        out.push(d);
    }
    let mut kind: Option<&RangeDatum> = None;
    for d in &out {
        match (kind, d) {
            (Some(RangeDatum::MinValue), RangeDatum::MinValue)
            | (Some(RangeDatum::MaxValue), RangeDatum::MaxValue) => {}
            (Some(RangeDatum::MinValue), _) => {
                return Err(DdlError::Parse(
                    "every bound following MINVALUE must also be MINVALUE".into(),
                ));
            }
            (Some(RangeDatum::MaxValue), _) => {
                return Err(DdlError::Parse(
                    "every bound following MAXVALUE must also be MAXVALUE".into(),
                ));
            }
            _ => {
                if matches!(d, RangeDatum::MinValue | RangeDatum::MaxValue) {
                    kind = Some(d);
                }
            }
        }
    }
    Ok(out)
}

/// transformPartitionBoundValue: a constant expression coerced to the key
/// type. `None` is NULL.
fn bound_value(
    interp: &PgCatalog,
    v: Option<&typedpg_pg_query::ast::Node>,
    key: &PartKey,
) -> Result<Option<Datum>, DdlError> {
    let (key_type, key_name) = (&key.type_oid, &key.name);
    use crate::coerce::{CoercionContext, coercion_pathway};
    use crate::expr::{TypeGoal, infer_expr};
    use crate::pg_catalog::oid;

    if let Some(inner) = v
        && (matches!(inner, ast::Node::ColumnRef(_))
            || inner
                .nodes()
                .any(|(n, ..)| matches!(n, typedpg_pg_query::NodeRef::ColumnRef(_))))
    {
        return Err(DdlError::Parse(
            "cannot use column reference in partition bound expression".into(),
        ));
    }
    crate::ddl::expr_kind::check_expr_kind(
        interp,
        v,
        crate::ddl::expr_kind::ExprKind::PartitionBound,
    )?;
    if let Some(ast::Node::AConst(c)) = v
        && c.isnull
    {
        return Ok(None);
    }
    let scope = crate::scope::Scope::default();
    let null_ctx = crate::nullability::NullabilityContext::default();
    let mut params = crate::param_collector::ParamCollector::default();
    let ctx = || crate::expr::Ctx::new(&scope, &null_ctx, interp);
    let found = infer_expr(v, ctx(), &mut params, TypeGoal::NONE)
        .map_err(|e| DdlError::Parse(e.to_string()))?;
    if found.type_oid != oid::UNKNOWN
        && *key_type != oid::UNKNOWN
        && coercion_pathway(
            *key_type,
            found.type_oid,
            CoercionContext::Assignment,
            interp,
        )
        .is_none()
    {
        return Err(DdlError::Parse(format!(
            "specified value cannot be cast to type {} for column \"{}\"",
            format_type_for_message(interp, *key_type),
            key_name.as_deref().unwrap_or("expression")
        )));
    }
    if *key_type != oid::UNKNOWN {
        // The literal must be valid input for the key type.
        let goal = TypeGoal::assignment(*key_type).with_typmod(key.typmod);
        infer_expr(v, ctx(), &mut params, goal).map_err(|e| DdlError::Parse(e.to_string()))?;
    }
    let Some(v) = v else {
        return Ok(Some(Datum::Opaque));
    };
    // evaluate_expr runs the expression coerced to the key's type: what
    // fails there (`2147483647 + 1`, `1 / 0`) fails the statement.
    match evaluated(interp, v, key, Session::of(interp)) {
        Outcome::Null => Ok(None),
        Outcome::Value(t, value) => Ok(Some(datum(interp, key, t, value))),
        Outcome::Unknown => Ok(Some(Datum::Opaque)),
        Outcome::Error(e) => Err(DdlError::Parse(e.raw(None).finalize_implicit().to_string())),
    }
}

/// What the bound expression `v` (or a row's value) gives, coerced to the
/// key's type. `session`: the one evaluating it — the migration's, creating a
/// bound; an application's, whose settings the analyzer can't know, writing a
/// row ([`Session::UNKNOWN`]).
fn evaluated(interp: &PgCatalog, v: &ast::Node, key: &PartKey, session: Session) -> Outcome {
    let base = interp.unwrap_domain(key.type_oid);
    crate::eval::executed(v, base, key.typmod, interp, session)
}

/// The value `value` of type `t`, as `key` compares it.
fn datum(interp: &PgCatalog, key: &PartKey, t: PgTypeOid, value: String) -> Datum {
    key.builtin_order
        .then(|| Value::of(interp, key, t, value))
        .flatten()
        .map_or(Datum::Opaque, Datum::Value)
}

/// Compare two range bound tuples: `None` when some value can't be
/// ordered.
fn cmp_range(a: &[RangeDatum], b: &[RangeDatum]) -> Option<Ordering> {
    for (x, y) in a.iter().zip(b) {
        let rank = |d: &RangeDatum| match d {
            RangeDatum::MinValue => 0,
            RangeDatum::Value(_) => 1,
            RangeDatum::MaxValue => 2,
        };
        match (x, y) {
            (RangeDatum::Value(Datum::Opaque), _) | (_, RangeDatum::Value(Datum::Opaque)) => {
                return None;
            }
            (RangeDatum::Value(p), RangeDatum::Value(q)) => match p.cmp(q)? {
                Ordering::Equal => continue,
                o => return Some(o),
            },
            _ => match rank(x).cmp(&rank(y)) {
                // Two equal infinities end the comparison.
                Ordering::Equal => return Some(Ordering::Equal),
                o => return Some(o),
            },
        }
    }
    Some(Ordering::Equal)
}

fn check_new_bound(
    interp: &PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
    bound: &Bound,
) -> Result<(), DdlError> {
    let part_name = relname_of(interp, part);
    let siblings: Vec<(PgClassOid, &Bound)> = inherit::children_of(interp, parent)
        .into_iter()
        .filter(|&c| c != part)
        .filter_map(|c| interp.partition_bounds.get(&c).map(|b| (c, b)))
        .collect();
    let overlap = |other: PgClassOid| {
        DdlError::Parse(format!(
            "partition \"{part_name}\" would overlap partition \"{}\"",
            relname_of(interp, other)
        ))
    };
    match bound {
        Bound::Default => {
            if let Some((other, _)) = siblings.iter().find(|(_, b)| matches!(b, Bound::Default)) {
                return Err(DdlError::Parse(format!(
                    "partition \"{part_name}\" conflicts with existing default partition \"{}\"",
                    relname_of(interp, *other)
                )));
            }
        }
        Bound::List(values) => {
            for value in values {
                for (other, b) in &siblings {
                    if let Bound::List(theirs) = b
                        && holds(theirs, value.as_ref()) == Some(true)
                    {
                        return Err(overlap(*other));
                    }
                }
            }
        }
        Bound::Range { lower, upper } => {
            if cmp_range(lower, upper).is_some_and(|o| o != Ordering::Less) {
                return Err(DdlError::Parse(format!(
                    "empty range bound specified for partition \"{part_name}\""
                )));
            }
            // check_new_partition_bound reports the partition its bound
            // search lands on: the one holding the new lower bound, else
            // the first after it — of those overlapping, the lowest.
            let overlapping = siblings.iter().filter_map(|(other, b)| match b {
                Bound::Range {
                    lower: their_lower,
                    upper: their_upper,
                } if cmp_range(lower, their_upper) == Some(Ordering::Less)
                    && cmp_range(their_lower, upper) == Some(Ordering::Less) =>
                {
                    Some((*other, their_lower))
                }
                _ => None,
            });
            if let Some((other, _)) =
                overlapping.min_by(|(_, a), (_, b)| cmp_range(a, b).unwrap_or(Ordering::Equal))
            {
                return Err(overlap(other));
            }
        }
        Bound::Hash { modulus, remainder } => {
            // Every modulus must divide the next larger one.
            let mut hashes: Vec<(i32, i32, PgClassOid)> = siblings
                .iter()
                .filter_map(|(c, b)| match b {
                    Bound::Hash { modulus, remainder } => Some((*modulus, *remainder, *c)),
                    _ => None,
                })
                .collect();
            hashes.sort();
            let factor_err = |detail: String| {
                DdlError::Parse(format!(
                    "every hash partition modulus must be a factor of the next larger modulus \
                     ({detail})"
                ))
            };
            if let Some(&(greater, _, other)) = hashes.iter().find(|(m, ..)| m > modulus)
                && greater % modulus != 0
            {
                return Err(factor_err(format!(
                    "The new modulus {modulus} is not a factor of {greater}, the modulus of \
                     existing partition \"{}\".",
                    relname_of(interp, other)
                )));
            }
            if let Some(&(lesser, _, other)) = hashes.iter().rev().find(|(m, ..)| m <= modulus)
                && modulus % lesser != 0
            {
                return Err(factor_err(format!(
                    "The new modulus {modulus} is not divisible by {lesser}, the modulus of \
                     existing partition \"{}\".",
                    relname_of(interp, other)
                )));
            }
            for &(m, r, other) in &hashes {
                let collide = if *modulus >= m {
                    remainder % m == r
                } else {
                    r % modulus == *remainder
                };
                if collide {
                    return Err(overlap(other));
                }
            }
        }
    }
    Ok(())
}

/// What the partition constraint of `part` (get_qual_from_partbound) says
/// of its rows, by the attnums of `parent`'s columns.
pub(crate) struct BoundFacts {
    /// Columns never NULL: every key a range bound is over (`key IS NOT
    /// NULL` for each, MINVALUE / MAXVALUE ones too), or a list bound's
    /// key when the list has no NULL — a key expression's strict columns.
    pub not_null: Vec<i16>,
    /// A list bound over a plain column: the values a non-NULL key is one
    /// of — when the key's equality is the column type's own (integers,
    /// or text / varchar under the column's collation), so a value equal
    /// to one of them by the key is so by the column's `=` too.
    pub values: Option<(i16, Vec<crate::nonnull::Literal>)>,
}

/// [`BoundFacts`] of partition `part` of `parent`. `None` for a default
/// or hash partition, which may hold any key (a NULL one included).
pub(crate) fn bound_facts(
    interp: &PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
) -> Option<BoundFacts> {
    use crate::nonnull::{LitKind, Literal};
    use crate::pg_catalog::oid;
    let spec = interp.partition_specs.get(&parent)?;
    match interp.partition_bounds.get(&part)? {
        Bound::Default | Bound::Hash { .. } => None,
        Bound::Range { .. } => Some(BoundFacts {
            not_null: spec
                .keys
                .iter()
                .flat_map(|k| k.strict_attnums.iter().copied())
                .collect(),
            values: None,
        }),
        Bound::List(values) => {
            let key = spec.keys.first()?;
            // A value the analyzer didn't compute may be NULL (`NULL::int +
            // 0`, `abs(NULL::int)`): the key is then not known NOT NULL.
            let has_null = values
                .iter()
                .any(|v| matches!(v, None | Some(Datum::Opaque)));
            let column = key
                .name
                .as_ref()
                .and_then(|_| key.strict_attnums.first().copied());
            let attr = column.and_then(|n| {
                interp
                    .attributes_of(parent)
                    .iter()
                    .find(|a| a.attnum == n)
                    .cloned()
            });
            let eqop = partition_key_eqops(interp, parent)
                .first()
                .copied()
                .flatten()
                .map(|o| o.get());
            let literals = attr.and_then(|a| {
                let base = interp.unwrap_domain(key.type_oid);
                let integer = [oid::INT2, oid::INT4, oid::INT8].contains(&base)
                    && matches!(eqop, Some(94 | 96 | 410));
                // texteq, under the column's own collation.
                let text = [oid::TEXT, oid::VARCHAR].contains(&base)
                    && eqop == Some(98)
                    && key.collation == a.attcollation;
                let lits: Option<Vec<Literal>> = values
                    .iter()
                    .flatten()
                    .map(|d| {
                        let kind = match () {
                            _ if integer => LitKind::Integer,
                            _ if text => LitKind::String,
                            _ => return None,
                        };
                        let text = d.value()?.text.clone();
                        Some(Literal { text, kind })
                    })
                    .collect();
                lits.map(|l| (a.attnum, l))
            });
            Some(BoundFacts {
                not_null: if has_null {
                    Vec::new()
                } else {
                    key.strict_attnums.clone()
                },
                values: literals,
            })
        }
    }
}

/// Where ExecFindPartition sends a row inserted into a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// The leaf partition the row lands in (the relation itself when it is
    /// not partitioned).
    Leaf(PgClassOid),
    /// No partition of this partitioned table (the root or a
    /// sub-partition the row was routed to) takes the row:
    /// `no partition of relation "…" found for row`.
    NoPartition(PgClassOid),
    /// The analyzer can't tell.
    Unknown,
}

impl Route {
    /// The leaf, when known.
    pub(crate) fn leaf(self) -> Option<PgClassOid> {
        match self {
            Route::Leaf(oid) => Some(oid),
            _ => None,
        }
    }
}

/// Where ExecFindPartition routes a row inserted into `relid`, through
/// every level of sub-partitioning — where the analyzer can tell: each key
/// a column whose value `value_of` gives (`Some(None)`: NULL), compared as
/// the bounds are. No partition takes the row only when it was compared
/// with every bound of its level and there is no default partition.
pub(crate) fn route_row<'a>(
    interp: &PgCatalog,
    relid: PgClassOid,
    value_of: &dyn Fn(&str) -> Option<Option<&'a typedpg_pg_query::ast::Node>>,
) -> Route {
    route_row_opt(interp, relid, value_of).unwrap_or(Route::Unknown)
}

/// [`route_row`], `None` standing for [`Route::Unknown`].
fn route_row_opt<'a>(
    interp: &PgCatalog,
    relid: PgClassOid,
    value_of: &dyn Fn(&str) -> Option<Option<&'a typedpg_pg_query::ast::Node>>,
) -> Option<Route> {
    let Some(spec) = interp.partition_specs.get(&relid) else {
        return Some(Route::Leaf(relid));
    };
    let mut row: Vec<Option<Datum>> = Vec::new();
    for key in &spec.keys {
        let value = match value_of(key.name.as_deref()?)? {
            None => None,
            // A domain's CHECK may reject the value as the row is built.
            Some(_) if interp.domain_has_checks(key.type_oid) => return None,
            // A row's value is read under the application session's
            // DateStyle and TimeZone.
            Some(v) => match evaluated(interp, v, key, Session::UNKNOWN) {
                Outcome::Null => None,
                Outcome::Value(t, value) => Some(datum(interp, key, t, value)),
                // (PG fails on an error first.)
                Outcome::Unknown | Outcome::Error(_) => return None,
            },
        };
        row.push(value);
    }
    let mut bounds = Vec::new();
    for child in inherit::children_of(interp, relid) {
        bounds.push((child, interp.partition_bounds.get(&child)?));
    }
    let default = || {
        bounds
            .iter()
            .find(|(_, b)| matches!(b, Bound::Default))
            .map(|(c, _)| *c)
    };
    // Whether every bound compared with the row: no partition taking it
    // then means none does.
    let mut decided = true;
    let mut found = None;
    match spec.strategy {
        Strategy::Hash => return None,
        Strategy::List => {
            let value = row.first()?;
            for (child, bound) in &bounds {
                let Bound::List(values) = bound else { continue };
                match holds(values, value.as_ref()) {
                    Some(true) => {
                        found = Some(*child);
                        break;
                    }
                    Some(false) => {}
                    None => decided = false,
                }
            }
        }
        // A NULL in a range key goes to the default partition.
        Strategy::Range if row.iter().any(Option::is_none) => {}
        Strategy::Range => {
            let row: Vec<RangeDatum> = row.into_iter().flatten().map(RangeDatum::Value).collect();
            for (child, bound) in &bounds {
                let Bound::Range { lower, upper } = bound else {
                    continue;
                };
                match (cmp_range(lower, &row), cmp_range(&row, upper)) {
                    (Some(lo), Some(hi)) => {
                        if lo != Ordering::Greater && hi == Ordering::Less {
                            found = Some(*child);
                            break;
                        }
                    }
                    _ => decided = false,
                }
            }
        }
    }
    let target = match found {
        Some(child) => child,
        None if decided => match default() {
            Some(child) => child,
            // get_partition_for_tuple found no partition, and there is no
            // default one to fall back on.
            None => return Some(Route::NoPartition(relid)),
        },
        None => return None,
    };
    route_row_opt(interp, target, value_of)
}

/// The partitions of `parent` in PartitionDesc order (partition_bounds_create):
/// range partitions by lower bound, list partitions by their smallest
/// non-NULL value (a NULL-only one after those), hash partitions by
/// (modulus, remainder), the default partition last. Bounds the analyzer
/// can't order (text values under a collation other than code point
/// order) come after the ordered ones, in creation order.
pub(crate) fn partition_desc_order(interp: &PgCatalog, parent: PgClassOid) -> Vec<PgClassOid> {
    let orderable = |d: &Datum| d.value().is_some_and(|v| matches!(v.order, Order::By(_)));
    let group = |b: Option<&Bound>| match b {
        Some(Bound::Default) => 4,
        None => 3,
        Some(Bound::List(values)) if values.iter().all(Option::is_none) => 2,
        Some(Bound::List(values)) if !values.iter().flatten().all(orderable) => 1,
        Some(Bound::Range { lower, .. })
            if lower
                .iter()
                .any(|d| matches!(d, RangeDatum::Value(v) if !orderable(v))) =>
        {
            1
        }
        Some(_) => 0,
    };
    let smallest = |values: &[Option<Datum>]| {
        values
            .iter()
            .flatten()
            .min_by(|a, b| a.cmp(b).unwrap_or(Ordering::Equal))
            .cloned()
    };
    let mut parts = inherit::children_of(interp, parent);
    parts.sort_by(|x, y| {
        let (a, b) = (
            interp.partition_bounds.get(x),
            interp.partition_bounds.get(y),
        );
        let first = group(a);
        let order = match (a, b) {
            _ if first != 0 || group(b) != 0 => None,
            (Some(Bound::List(a)), Some(Bound::List(b))) => {
                smallest(a).zip(smallest(b)).and_then(|(a, b)| a.cmp(&b))
            }
            (Some(Bound::Range { lower: a, .. }), Some(Bound::Range { lower: b, .. })) => {
                cmp_range(a, b)
            }
            (
                Some(Bound::Hash {
                    modulus: m1,
                    remainder: r1,
                }),
                Some(Bound::Hash {
                    modulus: m2,
                    remainder: r2,
                }),
            ) => Some((m1, r1).cmp(&(m2, r2))),
            _ => None,
        };
        first
            .cmp(&group(b))
            .then(order.unwrap_or(Ordering::Equal))
            .then_with(|| x.cmp(y))
    });
    parts
}
