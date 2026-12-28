//! The list of functions the analyzer's evaluator may run
//! (`typedpg_analyzer/src/eval/allowed.txt`), generated from the catalog
//! seed and the PostgreSQL sources `typedpg_pg_query` carries.
//!
//! It starts from every built-in immutable function and drops what the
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
    "bool", "int2", "int4", "int8", "numeric", "text", "varchar", "bpchar", "char", "date",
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
    // The server's build decides: NULL without ICU.
    ("icu_unicode_version", "depends on the server's build"),
];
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
            || p.provolatile != ProVolatile::Immutable
            || p.proretset
            || missing.contains(prosrc)
            || excluded.contains(prosrc)
            || !typedpg_pg_query::eval::is_builtin(prosrc)
        {
            continue;
        }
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
                "{} {prosrc}({}) {ret} {collation}",
                p.oid.get(),
                args.join(",")
            ),
        );
    }

    let mut out = String::from(
        "# The functions the evaluator may run: pg_proc.oid, prosrc(arguments), result,\n\
         # and the collations it may run under (any, a deterministic one, or C only).\n\
         # Generated by `cargo run -p typedpg_seed -- allowed`. Do not edit.\n",
    );
    for line in lines.values() {
        writeln!(out, "{line}").expect("writing to a string");
    }
    out
}
