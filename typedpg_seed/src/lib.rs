//! The list of functions the analyzer's evaluator may run
//! (`typedpg_analyzer/src/eval/allowed.txt`), generated from the catalog
//! seed and the PostgreSQL sources `typedpg_pg_query` carries.
//!
//! It starts from every built-in immutable function, and the stable ones that
//! depend on nothing the evaluator isn't given ([`STABLE`]), and drops what the
//! evaluator couldn't answer for: a type it doesn't carry as text, a C
//! function that isn't imported, and the few whose result depends on the
//! machine ([`EXCLUDED`]). What each listed function returns is compared
//! with a real server's by `typedpg_analyzer/tests/eval_oracle.rs`, which
//! fails for a function without a case.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

use typedpg_analyzer::{INTERNAL_LANGUAGE, PgCatalog, ProKind, ProVolatile};

/// The types whose values the evaluator carries.
const TYPES: &[&str] = &[
    "bool",
    "int2",
    "int4",
    "int8",
    "numeric",
    "text",
    "varchar",
    "bpchar",
    "char",
    "date",
    "time",
    "timetz",
    "timestamp",
    "timestamptz",
    "interval",
];

/// The stable functions that depend on nothing but the session's `TimeZone`,
/// which the evaluator takes: an execution may run them, not the planner.
const STABLE: &[&str] = &[
    "date_cmp_timestamptz",
    "date_eq_timestamptz",
    "date_ge_timestamptz",
    "date_gt_timestamptz",
    "date_le_timestamptz",
    "date_lt_timestamptz",
    "date_ne_timestamptz",
    "date_timestamptz",
    "extract_timestamptz",
    "in_range_timestamptz_interval",
    "time_timetz",
    "timestamp_at_local",
    "timestamp_cmp_timestamptz",
    "timestamp_eq_timestamptz",
    "timestamp_ge_timestamptz",
    "timestamp_gt_timestamptz",
    "timestamp_le_timestamptz",
    "timestamp_lt_timestamptz",
    "timestamp_ne_timestamptz",
    "timestamp_timestamptz",
    "timestamptz_at_local",
    "timestamptz_cmp_date",
    "timestamptz_cmp_timestamp",
    "timestamptz_date",
    "timestamptz_eq_date",
    "timestamptz_eq_timestamp",
    "timestamptz_ge_date",
    "timestamptz_ge_timestamp",
    "timestamptz_gt_date",
    "timestamptz_gt_timestamp",
    "timestamptz_le_date",
    "timestamptz_le_timestamp",
    "timestamptz_lt_date",
    "timestamptz_lt_timestamp",
    "timestamptz_mi_interval",
    "timestamptz_ne_date",
    "timestamptz_ne_timestamp",
    "timestamptz_pl_interval",
    "timestamptz_time",
    "timestamptz_timestamp",
    "timestamptz_timetz",
    "timestamptz_trunc",
    "timetz_at_local",
    "timetz_zone",
];

/// C functions left out though imported, and why.
const EXCLUDED: &[(&str, &str)] = &[
    // The result's number of digits is estimated with libm's logarithms,
    // which differ in their last bit between platforms.
    ("numeric_exp", LIBM),
    ("numeric_ln", LIBM),
    ("numeric_log", LIBM),
    ("numeric_power", LIBM),
    // Always an error: no database is in an encoding they convert from.
    ("to_ascii_default", NOT_UTF8),
    ("to_ascii_enc", NOT_UTF8),
    ("bpcharcmp", SIGN),
    ("btbpchar_pattern_cmp", SIGN),
    ("bttext_pattern_cmp", SIGN),
    ("bttextcmp", SIGN),
    ("casefold", LOCALE),
    ("initcap", LOCALE),
    ("lower", LOCALE),
    ("texticlike", LOCALE),
    ("texticnlike", LOCALE),
    ("unicode_is_normalized", LOCALE),
    ("unicode_normalize_func", LOCALE),
    ("upper", LOCALE),
    ("interval_hash", HASHINT8),
    ("interval_hash_extended", HASHINT8),
    ("time_hash", HASHINT8),
    ("time_hash_extended", HASHINT8),
    ("timestamp_hash", HASHINT8),
    ("timestamp_hash_extended", HASHINT8),
    ("timestamptz_hash", HASHINT8),
    ("timestamptz_hash_extended", HASHINT8),
    ("timetz_hash", HASHINT8),
    ("timetz_hash_extended", HASHINT8),
    // The server's build decides: NULL without ICU.
    ("icu_unicode_version", "depends on the server's build"),
];
const HASHINT8: &str = "calls hashint8, which isn't imported";
const LOCALE: &str = "needs the locale provider's tables";
const SIGN: &str = "only the sign of memcmp's result is defined";
const NOT_UTF8: &str = "not for UTF8";
const LIBM: &str = "depends on libm";

/// Functions of a text that don't look at its collation.
const COLLATION_UNUSED: &[&str] = &[
    "ascii",
    "bpchar",
    "bpchar_pattern_ge",
    "bpchar_pattern_gt",
    "bpchar_pattern_le",
    "bpchar_pattern_lt",
    "bpcharlen",
    "bpcharoctetlen",
    "btrim",
    "btrim1",
    "char_bpchar",
    "char_text",
    "extract_date",
    "extract_interval",
    "extract_time",
    "extract_timestamp",
    "extract_timestamptz",
    "extract_timetz",
    "interval_trunc",
    "like_escape",
    "lpad",
    "ltrim",
    "ltrim1",
    "quote_ident",
    "quote_literal",
    "quote_nullable",
    "repeat",
    "rpad",
    "rtrim",
    "rtrim1",
    "text_char",
    "text_left",
    "text_pattern_ge",
    "text_pattern_gt",
    "text_pattern_le",
    "text_pattern_lt",
    "text_reverse",
    "text_right",
    "text_substr",
    "text_substr_no_len",
    "textcat",
    "textlen",
    "textoctetlen",
    "textoverlay",
    "textoverlay_no_len",
    "timestamp_trunc",
    "timestamp_zone",
    "timestamptz_mi_interval_at_zone",
    "timestamptz_pl_interval_at_zone",
    "timestamptz_trunc",
    "timestamptz_trunc_zone",
    "timestamptz_zone",
    "timetz_zone",
    "translate",
    "unicode_assigned",
    "unistr",
    "varchar",
];

/// Functions of a text that are the same under any deterministic collation
/// (they compare bytes): a database's default one always is.
const COLLATION_DETERMINISTIC: &[&str] = &[
    "bpchareq",
    "bpcharne",
    "hashbpchar",
    "hashbpcharextended",
    "hashtext",
    "hashtextextended",
    "replace_text",
    "split_part",
    "text_starts_with",
    "texteq",
    "textlike",
    "textne",
    "textnlike",
    "textpos",
];

/// The text of `allowed.txt` for `catalog`, a clean one.
pub fn allow_list(catalog: &PgCatalog) -> String {
    let stubs = include_str!("../../typedpg_pg_query/postgres/typedpg/stubs_functions.c");
    let missing: HashSet<&str> = stubs
        .lines()
        .filter_map(|l| {
            l.strip_prefix("void ")?
                .split_once('(')
                .map(|(name, _)| name)
        })
        .collect();
    let excluded: HashSet<&str> = EXCLUDED.iter().map(|(name, _)| *name).collect();
    let type_name = |t| {
        catalog
            .get_type(t)
            .map(|t| t.typname.as_str())
            .filter(|t| TYPES.contains(t))
    };
    let collatable = |t: &str| ["text", "varchar", "bpchar"].contains(&t);

    let mut lines = BTreeMap::new();
    for p in catalog.pg_proc().values() {
        let Some(prosrc) = p.prosrc.as_deref() else {
            continue;
        };
        if p.prolang != INTERNAL_LANGUAGE
            || p.prokind != ProKind::Function
            || p.proretset
            || missing.contains(prosrc)
            || excluded.contains(prosrc)
            || !typedpg_pg_query::eval::is_builtin(prosrc)
        {
            continue;
        }
        let volatility = match p.provolatile {
            ProVolatile::Immutable => "immutable",
            ProVolatile::Stable if STABLE.contains(&prosrc) => "stable",
            _ => continue,
        };
        let args: Option<Vec<&str>> = p.proargtypes.iter().map(|t| type_name(*t)).collect();
        let (Some(args), Some(ret)) = (args, type_name(p.prorettype)) else {
            continue;
        };
        let collation = if !args.iter().any(|t| collatable(t)) || COLLATION_UNUSED.contains(&prosrc)
        {
            "any"
        } else if COLLATION_DETERMINISTIC.contains(&prosrc) {
            "deterministic"
        } else {
            "C"
        };
        lines.insert(
            p.oid.get(),
            format!(
                "{} {prosrc}({}) {ret} {collation} {volatility}",
                p.oid.get(),
                args.join(",")
            ),
        );
    }

    let mut out = String::from(
        "# The functions the evaluator may run: pg_proc.oid, prosrc(arguments), result,\n\
         # the collations it may run under (any, a deterministic one, or C only), and\n\
         # its volatility.\n\
         # Generated by `cargo run -p typedpg_seed -- allowed`. Do not edit.\n",
    );
    for line in lines.values() {
        writeln!(out, "{line}").expect("writing to a string");
    }
    out
}
