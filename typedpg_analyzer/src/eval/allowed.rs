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
    collations: Collations,
    volatility: ProVolatile,
}

static ALLOWED: LazyLock<HashMap<u32, Allowed>> = LazyLock::new(|| {
    include_str!("allowed.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let mut words = l.split(' ');
            let mut word = || words.next().expect("allowed.txt: five words a line");
            let oid = word().parse().expect("allowed.txt: an OID first");
            let (prosrc, _) = word().split_once('(').expect("allowed.txt: a signature");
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
    args: impl Iterator<Item = PgTypeOid>,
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
        && args.eq(proc.proargtypes.iter().copied())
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

/// Whether `text` is a value of type `t` as the evaluator carries it: of a
/// date or time, the text that reads the same under every setting (another is
/// a literal nothing could read).
pub(super) fn readable(t: PgTypeOid, text: &str) -> bool {
    carried(t)
        && (!super::depends_on_settings(t)
            || pg::input(&pg::Session::default(), t.get(), None, text)
                == pg::Outcome::Value(text.to_owned()))
}

/// Whether the evaluator carries the values of type `t`: its input and output
/// functions are imported, and depend on nothing it isn't given.
pub(super) fn carried(t: PgTypeOid) -> bool {
    super::depends_on_settings(t)
        || [
            oid::BOOL,
            oid::INT2,
            oid::INT4,
            oid::INT8,
            oid::NUMERIC,
            oid::TEXT,
            oid::VARCHAR,
            oid::BPCHAR,
            oid::CHAR,
        ]
        .contains(&t)
}
