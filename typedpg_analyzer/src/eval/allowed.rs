//! The functions the evaluator may run (`allowed.txt`, which
//! `typedpg_seed` generates), and the types whose values it carries.

use std::collections::HashMap;
use std::sync::LazyLock;

use typedpg_pg_query::eval as pg;

use super::collation::Collation;
use crate::ddl::cooked::{Cooked, constant};
use crate::oid::{PgProcOid, PgTypeOid};
use crate::pg_catalog::{INTERNAL_LANGUAGE, PgCatalog, PgProc, ProVolatile, SQL_LANGUAGE, oid};

/// The collations a function gives the same result under as under C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Collations {
    /// It doesn't look at the collation.
    Any,
    /// It compares bytes under any deterministic one.
    Deterministic,
    C,
}

struct Allowed {
    prosrc: &'static str,
    /// It takes `"any"` arguments: values of any types carried.
    any: bool,
    collations: Collations,
    volatility: ProVolatile,
}

const LIST: &str = include_str!("allowed.txt");

/// The types whose values the evaluator carries, and the type of the values
/// each holds.
static CARRIED: LazyLock<HashMap<u32, u32>> = LazyLock::new(|| {
    LIST.lines()
        .filter_map(|l| {
            let mut words = l.strip_prefix("type ")?.split(' ');
            Some((words.next()?.parse().ok()?, words.nth(1)?.parse().ok()?))
        })
        .collect()
});

static ALLOWED: LazyLock<HashMap<u32, Allowed>> = LazyLock::new(|| {
    LIST.lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with("type "))
        .map(|l| {
            let mut words = l.split(' ');
            let mut word = || words.next().expect("allowed.txt: five words a line");
            let oid = word().parse().expect("allowed.txt: an OID first");
            let (prosrc, args) = word().split_once('(').expect("allowed.txt: a signature");
            let any = args.trim_end_matches(')').split(',').any(|t| t == "any");
            word();
            let collations = match word() {
                "any" => Collations::Any,
                "deterministic" => Collations::Deterministic,
                "C" => Collations::C,
                other => panic!("allowed.txt: collation {other}"),
            };
            let volatility = match word() {
                "immutable" => ProVolatile::Immutable,
                "stable" => ProVolatile::Stable,
                other => panic!("allowed.txt: volatility {other}"),
            };
            let allowed = Allowed {
                prosrc,
                any,
                collations,
                volatility,
            };
            (oid, allowed)
        })
        .collect()
});

/// Whether running `proc` over arguments of the types `args` with the input
/// collation `collation` gives what a server's does: it is still the
/// built-in function the list names (a migration may have replaced,
/// altered or configured it). A stable one is only run by an execution
/// (`executing`).
pub(super) fn may_run(
    interp: &PgCatalog,
    proc: &PgProc,
    mut args: impl Iterator<Item = PgTypeOid>,
    collation: Collation,
    executing: bool,
) -> bool {
    let Some(allowed) = ALLOWED.get(&proc.oid.get()) else {
        return false;
    };
    let collation_fits = match allowed.collations {
        Collations::Any => true,
        Collations::Deterministic => collation.is_deterministic(interp),
        Collations::C => collation.is_c(),
    };
    collation_fits
        && proc.prolang == INTERNAL_LANGUAGE
        && proc.prosrc.as_deref() == Some(allowed.prosrc)
        && proc.provolatile == allowed.volatility
        && (executing || allowed.volatility == ProVolatile::Immutable)
        && !interp.procs_with_config.contains(&proc.oid)
        && if allowed.any {
            // (The last one is VARIADIC.)
            args.all(carried)
        } else {
            args.eq(proc.proargtypes.iter().copied())
        }
}

/// Whether the built-in `proc`, as the server defines it, never returns NULL,
/// whatever it is given.
pub(super) fn never_null(interp: &PgCatalog, proc: PgProcOid) -> bool {
    let Some(allowed) = ALLOWED.get(&proc.get()) else {
        return false;
    };
    matches!(
        allowed.prosrc,
        "text_concat" | "pg_num_nulls" | "pg_num_nonnulls"
    ) && interp.pg_proc.get(&proc).is_some_and(|p| {
        p.prolang == INTERNAL_LANGUAGE && p.prosrc.as_deref() == Some(allowed.prosrc)
    })
}

/// Whether `proc` prints its arguments, `"any"` ones, as their types' output
/// functions do.
pub(super) fn prints(proc: PgProcOid) -> bool {
    ALLOWED.get(&proc.get()).is_some_and(|a| a.any)
}

/// The built-in SQL functions that are another one given a last argument:
/// `round(x)` is `round(x, 0)`, `lpad(s, n)` is `lpad(s, n, ' ')`.
const INLINED: &[(u32, u32, PgTypeOid, &str)] = &[
    (879, 873, oid::TEXT, " "),
    (880, 874, oid::TEXT, " "),
    (1708, 1707, oid::INT4, "0"),
    (1710, 1709, oid::INT4, "0"),
];

/// The built-in SQL functions that are another one over their arguments
/// converted to `text`: `text || anynonarray`, `anynonarray || text`,
/// `quote_literal(anyelement)`, `quote_nullable(anyelement)`.
const OVER_TEXT: &[(u32, u32)] = &[(2003, 1258), (2004, 1258), (1285, 1283), (1290, 1289)];

/// The function `proc` calls when it is one of [`OVER_TEXT`], as the server
/// defines it.
pub(super) fn over_text(interp: &PgCatalog, proc: &PgProc) -> Option<PgProcOid> {
    let (_, target) = OVER_TEXT.iter().find(|(p, _)| *p == proc.oid.get())?;
    is_builtin_sql(interp, proc).then(|| PgProcOid::from_raw(*target))
}

/// Whether the built-in SQL function `proc` is as the server defines it,
/// which the planner inlines.
fn is_builtin_sql(interp: &PgCatalog, proc: &PgProc) -> bool {
    proc.prolang == SQL_LANGUAGE
        && proc.provolatile != ProVolatile::Volatile
        && !interp.routine_bodies.contains_key(&proc.oid)
        && !interp.procs_with_config.contains(&proc.oid)
}

/// The function `proc` calls and the last argument it gives it, when it is
/// one of [`INLINED`], as the server defines it.
pub(super) fn inlined(interp: &PgCatalog, proc: &PgProc) -> Option<(PgProcOid, Cooked)> {
    let (_, target, t, value) = INLINED.iter().find(|(p, ..)| *p == proc.oid.get())?;
    is_builtin_sql(interp, proc).then(|| {
        (
            PgProcOid::from_raw(*target),
            constant(*t, Some((*value).to_owned())),
        )
    })
}

/// Whether `text` is a value of type `t` as the evaluator carries it: the
/// text its output function writes, a date or time in the form that reads the
/// same under every setting. (Another is a literal nothing could read.)
pub(super) fn readable(t: PgTypeOid, text: &str) -> bool {
    carried(t)
        && pg::input(&pg::Session::default(), t.get(), None, text)
            == pg::Outcome::Value(text.to_owned())
}

/// Whether the evaluator carries the values of type `t`: its input and output
/// functions are imported, and depend on nothing it isn't given.
pub(super) fn carried(t: PgTypeOid) -> bool {
    CARRIED.contains_key(&t.get())
}

/// The type of the values type `t`, a carried one, holds: an array's elements,
/// a range's or multirange's bounds; any other's is itself.
pub(super) fn element(t: PgTypeOid) -> PgTypeOid {
    CARRIED.get(&t.get()).map_or(t, |e| PgTypeOid::from_raw(*e))
}
