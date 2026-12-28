//! Parse-time validation of untyped string literals against a target type.
//!
//! When PostgreSQL coerces an `unknown` *constant* to a concrete type (an
//! explicit `'x'::T` cast, an operator/function argument, a CASE/COALESCE
//! branch, an INSERT/UPDATE assignment, a WHERE/LIMIT clause, …) it runs the
//! type's input function immediately, at parse-analysis time — so `'x'::int`
//! fails `prepare` with `invalid input syntax for type integer: "x"`.
//!
//! The literals of the built-in types are read by PostgreSQL's own input
//! functions ([`crate::eval::input`]). What is left here is what those read
//! from the catalog: enums, domains, composites, and the containers of them,
//! split by PostgreSQL's code ([`typedpg_pg_query::eval::Parts`]) and each part
//! read by its own type. `xml` and the reg* types, whose input the evaluator
//! doesn't have, are in `xml_input` and `reg_input`.
//!
//! The contract is **conservative**: [`validate`] must never reject a string
//! PostgreSQL's input function would accept. When in doubt, accept. Each
//! rejection carries PostgreSQL's message, its DETAIL in parentheses.

use typedpg_pg_query::eval::{self as pg, Parts};

use crate::eval::{self, Outcome, Session};
use crate::oid::PgTypeOid;
use crate::pg_catalog::{PgCatalog, TypCategory, TypType, oid};

/// Validate a container's elements (an array's, a record's fields, a
/// range's bounds) without noting what reg* ones name: a stored constant
/// depends on the object of a scalar reg* value only
/// (find_expr_references_walker doesn't look inside an array or a
/// composite datum).
fn unnoted(f: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    crate::ddl::depend::collect(f).0
}

/// Outcome of validating literal `content` against `target`: `Ok(())` when PG
/// would accept it (or we can't tell), `Err(message)` with PG's verbatim
/// parse-time error when it provably wouldn't.
pub(crate) fn validate(
    content: &str,
    target: PgTypeOid,
    snapshot: &PgCatalog,
) -> Result<(), String> {
    validate_with_typmod(content, target, None, snapshot)
}

/// [`validate`] with the type modifier of the coercion's target (`None` is
/// PG's `-1`): an explicit cast's written typmod, an assigned column's
/// typmod — every other coercion (operator and function arguments,
/// CASE/COALESCE/UNION common types) has `-1`. `coerce_type` hands it to
/// the input function only for interval ("we *must* pass the typmod or it
/// won't be able to obey the bizarre SQL-spec input rules"): the field
/// restriction decides how bare numbers and `mm:ss` fields decode (`'1 1'`
/// is valid as `interval day to hour`, not as `interval`). Every other
/// input function, `array_in` included, gets `-1`.
pub(crate) fn validate_with_typmod(
    content: &str,
    target: PgTypeOid,
    typmod: Option<i32>,
    snapshot: &PgCatalog,
) -> Result<(), String> {
    // Domain values are validated by the *base* type's input function, and
    // PG's message names the base type (`'x'::posint` → `… for type integer`).
    // coerce_type hands it the domain's base typmod instead of the target's.
    let base = snapshot.unwrap_domain(target);
    let typmod = if base == target {
        typmod
    } else {
        snapshot.effective_typmod(target, None)
    };
    read(
        content,
        base,
        typmod.filter(|_| base == oid::INTERVAL),
        snapshot,
    )
}

/// What type `t`'s input function, given `typmod`, says of `content`.
fn read(
    content: &str,
    t: PgTypeOid,
    typmod: Option<i32>,
    snapshot: &PgCatalog,
) -> Result<(), String> {
    if eval::carries(t) {
        return match eval::input(&Session::of(snapshot), t, typmod, content) {
            Outcome::Error(e) => Err(e.with_detail()),
            _ => Ok(()),
        };
    }
    // record_in (rowtypes.c) can't build a value without a row type:
    // `'(1,2)'::record` fails whatever the content (0A000).
    if t == oid::RECORD {
        return Err("input of anonymous composite types is not implemented".to_string());
    }
    let Some(ty) = snapshot.get_type(t) else {
        return Ok(());
    };
    match ty.typtype {
        TypType::Enum => return read_enum(content, t, snapshot),
        TypType::Composite => {
            return match ty.typrelid {
                Some(relid) => unnoted(|| read_record(content, relid, snapshot)),
                None => Ok(()),
            };
        }
        TypType::Range => return unnoted(|| read_range(content, t, snapshot)),
        TypType::Multirange => {
            return match snapshot.range_of_multirange(t) {
                Some(range) => unnoted(|| {
                    read_parts(pg::multirange_parts(content), |r| {
                        read_range(r.unwrap_or_default(), range, snapshot)
                    })
                }),
                None => Ok(()),
            };
        }
        _ => {}
    }
    if ty.typcategory == TypCategory::Array
        && let Some(elem) = ty.typelem
        && snapshot.array_type_of(elem) == Some(t)
        && let Some(elem_ty) = snapshot.get_type(elem)
    {
        let parts = pg::array_parts(elem_ty.typdelim as u32 as u8, content);
        return unnoted(|| read_parts(parts, |value| read_element(value, elem, None, snapshot)));
    }

    if snapshot.namespace_name(ty.typnamespace) != Some("pg_catalog") {
        return Ok(());
    }
    match ty.typname.as_str() {
        // The object-resolving reg* family: an OID, or a name looked up at
        // parse time — see `reg_input`.
        name @ ("regproc" | "regprocedure" | "regoper" | "regoperator" | "regclass" | "regtype"
        | "regcollation" | "regconfig" | "regdictionary" | "regnamespace" | "regrole"
        | "regdatabase") => crate::reg_input::validate(name, content, snapshot),
        "xml" => crate::xml_input::validate(content),
        // Internal statistics / parse-tree / index-support types whose
        // input functions unconditionally refuse input. The message string
        // is the input function's own (note `pg_brin_minmax_multi_summary`'s
        // drops the prefix) — verified against PG 18.
        name @ ("pg_node_tree"
        | "gtsvector"
        | "pg_mcv_list"
        | "pg_brin_bloom_summary"
        | "pg_brin_minmax_multi_summary"
        | "pg_ddl_command"
        // Pseudo-types with a dummy input function. (The polymorphic ones
        // a cast returns its typed operand as — `anyelement`, `"any"`, … —
        // never reach their input function, and `anyenum` refuses an
        // unknown operand before it: `cannot cast type unknown to anyenum`.)
        | "anyarray"
        | "anyrange"
        | "anymultirange"
        | "anycompatiblearray"
        | "anycompatiblerange"
        | "anycompatiblemultirange"
        | "trigger"
        | "event_trigger"
        | "language_handler"
        | "fdw_handler"
        | "table_am_handler"
        | "index_am_handler"
        | "tsm_handler") => {
            let msg_name = match name {
                "pg_brin_minmax_multi_summary" => "brin_minmax_multi_summary",
                other => other,
            };
            Err(format!("cannot accept a value of type {msg_name}"))
        }
        _ => Ok(()),
    }
}

/// `enum_in`: an exact label (no whitespace trimming, case-sensitive).
fn read_enum(content: &str, t: PgTypeOid, snapshot: &PgCatalog) -> Result<(), String> {
    // PG renders the enum's name search-path aware (`st`, `s2.en2`).
    let name = || crate::ddl::util::format_type_for_message(snapshot, t);
    if !snapshot.enum_labels_of(t).contains(&content) {
        return Err(format!(
            "invalid input value for enum {}: \"{content}\"",
            name()
        ));
    }
    // check_safe_enum_use (enum.c): a label added by ALTER TYPE ... ADD
    // VALUE is unusable until its transaction commits.
    if snapshot
        .uncommitted_enum_labels
        .contains(&(t, content.to_owned()))
    {
        return Err(format!(
            "unsafe use of new value \"{content}\" of enum type {} (New enum values must be \
             committed before they can be used.)",
            name()
        ));
    }
    Ok(())
}

/// The parts of a container literal, each read in order as `f` does (`None`:
/// NULL), and the error in its structure, which its input function meets
/// after them.
fn read_parts(
    parts: Option<Parts>,
    mut f: impl FnMut(Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
    let Some(parts) = parts else {
        return Ok(());
    };
    for item in &parts.items {
        f(item.as_deref())?;
    }
    match parts.error {
        Some(e) => Err(eval::Failure::new(e).with_detail()),
        None => Ok(()),
    }
}

/// An array's element or a composite's field, of type `t`: read by its type's
/// input function, a domain's (`domain_in`, which isn't strict) checking its
/// constraints on the spot.
fn read_element(
    value: Option<&str>,
    t: PgTypeOid,
    typmod: Option<i32>,
    snapshot: &PgCatalog,
) -> Result<(), String> {
    let Some(value) = value else {
        // Any NOT NULL constraint along the domain chain rejects it, as does a
        // CHECK a NULL fails — naming the outermost domain.
        return snapshot.domain_null_violation(t).map_or(Ok(()), Err);
    };
    read(
        value,
        snapshot.unwrap_domain(t),
        snapshot.effective_typmod(t, typmod),
        snapshot,
    )?;
    let literal = crate::nonnull::Literal {
        text: value.to_owned(),
        kind: crate::nonnull::LitKind::String,
    };
    snapshot
        .domain_value_violation(t, &literal)
        .map_or(Ok(()), Err)
}

/// `record_in` for the row type of relation `relid`: a field per column, each
/// read with its column's type and type modifier.
fn read_record(
    content: &str,
    relid: crate::oid::PgClassOid,
    snapshot: &PgCatalog,
) -> Result<(), String> {
    let columns: Vec<(PgTypeOid, Option<i32>)> = snapshot
        .attributes_of(relid)
        .iter()
        .filter(|a| a.attnum > 0)
        .map(|a| (a.atttypid, a.atttypmod))
        .collect();
    let mut column = columns.iter();
    read_parts(
        pg::record_parts(columns.len(), content),
        |field| match column.next() {
            Some((t, typmod)) => read_element(field, *t, *typmod, snapshot),
            None => Ok(()),
        },
    )
}

/// `range_in` for a range type of the catalog's: its bounds, and their order
/// where it is that of the subtype's values here. (A canonical function is the
/// user's.)
fn read_range(content: &str, range: PgTypeOid, snapshot: &PgCatalog) -> Result<(), String> {
    if eval::carries(range) {
        return read(content, range, None, snapshot);
    }
    let Some(subtype) = snapshot.range_subtype(range) else {
        return Ok(());
    };
    let parts = pg::range_parts(content);
    let bounds = parts.as_ref().map_or(Vec::new(), |p| p.items.clone());
    read_parts(parts, |bound| match bound {
        Some(_) => read_element(bound, subtype, None, snapshot),
        // No such bound: no value to read.
        None => Ok(()),
    })?;
    if let [Some(lower), Some(upper)] = bounds.as_slice()
        && orders_by_value(range, snapshot)
    {
        let value = |text: &str| {
            Some(
                eval::input(&Session::of(snapshot), subtype, None, text)
                    .value()?
                    .1,
            )
        };
        if let (Some(lower), Some(upper)) = (value(lower), value(upper))
            && eval::compare(subtype, &lower, &upper) == Some(std::cmp::Ordering::Greater)
        {
            return Err(
                "range lower bound must be less than or equal to range upper bound".to_string(),
            );
        }
    }
    Ok(())
}

/// Whether the bounds of `range` order as [`eval::compare`] orders its
/// subtype: by the default btree operator class (`pg_range.rngsubopc`) — a
/// custom one may order any way — and, for text, under a code-point collation.
fn orders_by_value(range: PgTypeOid, snapshot: &PgCatalog) -> bool {
    let Some(range) = snapshot.pg_range.get(&range) else {
        return false;
    };
    let Some(opclass) = range
        .rngsubopc
        .and_then(|c| crate::ddl::opclass::opclass_by_oid(snapshot, c))
    else {
        return false;
    };
    let opcintype = match range.rngsubtype {
        oid::VARCHAR => oid::TEXT,
        t => t,
    };
    opclass.opcdefault
        && opclass.opcmethod == "btree"
        && opclass.opcintype == opcintype
        && snapshot.namespace_name(opclass.opcnamespace) == Some("pg_catalog")
        && range
            .rngcollation
            .is_none_or(|c| crate::ddl::tables::partbound::orders_by_code_point(snapshot, c))
}

/// The value of the literal `content` of a built-in type `t` whose input reads
/// no setting, or its error; `None` where it isn't certain.
pub(crate) fn value(t: PgTypeOid, content: &str) -> Result<Option<String>, String> {
    match eval::input(&Session::UNKNOWN, t, None, content) {
        Outcome::Value(_, value) => Ok(Some(value)),
        Outcome::Error(e) => Err(e.with_detail()),
        Outcome::Null | Outcome::Unknown => Ok(None),
    }
}

/// The array literal `content` of type `elem`, when it is well formed: the
/// element delimiter is the element type's `typdelim`, `;` for `box`.
pub(crate) fn array_parts(content: &str, elem: PgTypeOid, snapshot: &PgCatalog) -> Option<Parts> {
    let delimiter = snapshot.get_type(elem)?.typdelim as u32 as u8;
    pg::array_parts(delimiter, content).filter(|p| p.error.is_none())
}

/// The array literal `content` of a type not known, but that isn't `box[]`.
pub(crate) fn some_array_parts(content: &str) -> Option<Parts> {
    pg::array_parts(b',', content).filter(|p| p.error.is_none())
}

/// True unless the array literal `content`, whatever its type, provably parses
/// to an array with no NULL element (an unquoted `NULL`, in any case, is a NULL
/// element; `"NULL"` is a string). A malformed literal reports `true`, and one
/// that also parses as a `box[]`, delimited by `;`, is checked as both.
/// Exposed for the nullability of `x = ANY('{…}')`.
pub(crate) fn array_literal_may_contain_null(content: &str) -> bool {
    let null_in = |parts: Parts| parts.items.iter().any(Option::is_none);
    some_array_parts(content).is_none_or(null_in)
        || content.contains(';')
            && pg::array_parts(b';', content)
                .filter(|p| p.error.is_none())
                .is_some_and(null_in)
}
