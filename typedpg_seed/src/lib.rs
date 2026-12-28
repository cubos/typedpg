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

use typedpg_analyzer::{INTERNAL_LANGUAGE, PgCatalog, PgType, PgTypeOid, ProKind, ProVolatile};

/// The types whose values the evaluator carries, with the arrays of them: their
/// input and output functions are imported.
/// Left out are those that read the catalog (`regclass`…) or a library the
/// server is built with (`xml`), and those nothing can be read as.
const TYPES: &[&str] = &[
    "bool",
    "bytea",
    "char",
    "name",
    "int8",
    "int2",
    "int2vector",
    "int4",
    "text",
    "oid",
    "tid",
    "xid",
    "cid",
    "oidvector",
    "json",
    "jsonb",
    "point",
    "lseg",
    "path",
    "box",
    "polygon",
    "line",
    "cidr",
    "float4",
    "float8",
    "circle",
    "macaddr8",
    "money",
    "macaddr",
    "inet",
    "aclitem",
    "bpchar",
    "varchar",
    "date",
    "time",
    "timestamp",
    "timestamptz",
    "interval",
    "timetz",
    "bit",
    "varbit",
    "numeric",
    "refcursor",
    "uuid",
    "pg_lsn",
    "tsvector",
    "tsquery",
    "jsonpath",
    "txid_snapshot",
    "pg_snapshot",
    "xid8",
    "oid8",
    "pg_ndistinct",
    "pg_dependencies",
    "int4range",
    "numrange",
    "tsrange",
    "tstzrange",
    "daterange",
    "int8range",
    "int4multirange",
    "nummultirange",
    "tsmultirange",
    "tstzmultirange",
    "datemultirange",
    "int8multirange",
];

/// Those of [`TYPES`] whose literals are read for the errors they raise alone:
/// their value depends on the server's locale or its roles.
const VALUE_UNKNOWN: &[&str] = &["money", "aclitem"];

/// The stable functions that depend on nothing but the session's `TimeZone`
/// and, for `"any"` arguments, how their values are printed, which the
/// evaluator takes: an execution may run them, not the planner.
const STABLE: &[&str] = &[
    "text_concat",
    "text_concat_ws",
    "text_format",
    "text_format_nv",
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
const EXCLUDED: &[(&str, &[&str])] = &[
    (
        "the result, or its number of digits, comes from libm's functions, which \
         differ in their last bit between platforms",
        &[
            "numeric_exp",
            "numeric_ln",
            "numeric_log",
            "numeric_power",
            "circle_poly",
            "dacos",
            "dacosd",
            "dacosh",
            "dasin",
            "dasind",
            "dasinh",
            "datan",
            "datan2",
            "datan2d",
            "datand",
            "datanh",
            "dcbrt",
            "dcos",
            "dcosd",
            "dcosh",
            "dcot",
            "dcotd",
            "derf",
            "derfc",
            "dexp",
            "dgamma",
            "dlgamma",
            "dlog1",
            "dlog10",
            "dpow",
            "dsin",
            "dsind",
            "dsinh",
            "dtan",
            "dtand",
            "dtanh",
        ],
    ),
    (
        "always an error: no database is in an encoding they convert from",
        &["to_ascii_default", "to_ascii_enc", "to_ascii_encname"],
    ),
    (
        "only the sign of memcmp's result is defined",
        &[
            "bpcharcmp",
            "btbpchar_pattern_cmp",
            "bttext_pattern_cmp",
            "bttextcmp",
            "btnamecmp",
            "btnametextcmp",
            "bttextnamecmp",
            "byteacmp",
            "bitcmp",
            "tsvector_cmp",
            "uuid_cmp",
            "network_cmp",
        ],
    ),
    (
        "orders strings by the database's collation",
        &["jsonb_cmp", "jsonb_ge", "jsonb_gt", "jsonb_le", "jsonb_lt"],
    ),
    (
        "needs the locale provider's tables",
        &[
            "casefold",
            "initcap",
            "nameiclike",
            "nameicnlike",
            "texticlike",
            "texticnlike",
            "unicode_is_normalized",
            "unicode_normalize_func",
        ],
    ),
    (
        "calls hashint8, which isn't imported",
        &[
            "hashoid8",
            "hashoid8extended",
            "hashxid8",
            "hashxid8extended",
            "interval_hash",
            "interval_hash_extended",
            "pg_lsn_hash",
            "pg_lsn_hash_extended",
            "time_hash",
            "time_hash_extended",
            "timestamp_hash",
            "timestamp_hash_extended",
            "timestamptz_hash",
            "timestamptz_hash_extended",
            "timetz_hash",
            "timetz_hash_extended",
        ],
    ),
    (
        "works on the state of an aggregate",
        &[
            "float4_accum",
            "float8_accum",
            "float8_avg",
            "float8_combine",
            "float8_corr",
            "float8_covar_pop",
            "float8_covar_samp",
            "float8_regr_accum",
            "float8_regr_avgx",
            "float8_regr_avgy",
            "float8_regr_combine",
            "float8_regr_intercept",
            "float8_regr_r2",
            "float8_regr_slope",
            "float8_regr_sxx",
            "float8_regr_sxy",
            "float8_regr_syy",
            "float8_stddev_pop",
            "float8_stddev_samp",
            "float8_var_pop",
            "float8_var_samp",
            "int2_avg_accum",
            "int4_avg_accum",
            "int4_avg_combine",
            "int8_avg",
        ],
    ),
    ("reads the catalog", &["btvarstrequalimage"]),
    (
        "its code for each processor isn't imported",
        &["crc32c_bytea"],
    ),
    (
        "depends on the server's build: NULL without ICU",
        &["icu_unicode_version"],
    ),
];

/// Functions of a text that don't look at its collation.
const COLLATION_UNUSED: &[&str] = &[
    "ascii",
    "binary_decode",
    "binary_encode",
    "bpchar",
    "bpchar_name",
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
    "interval_part",
    "interval_trunc",
    "json_extract_path",
    "json_extract_path_text",
    "json_object",
    "json_object_field",
    "json_object_field_text",
    "json_object_two_arg",
    "jsonb_delete",
    "jsonb_delete_array",
    "jsonb_delete_path",
    "jsonb_exists",
    "jsonb_exists_all",
    "jsonb_exists_any",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_insert",
    "jsonb_object",
    "jsonb_object_field",
    "jsonb_object_field_text",
    "jsonb_object_two_arg",
    "jsonb_set",
    "jsonb_set_lax",
    "like_escape",
    "lpad",
    "ltrim",
    "ltrim1",
    "name_bpchar",
    "name_text",
    "nameconcatoid",
    "quote_ident",
    "quote_literal",
    "quote_nullable",
    "range_constructor3",
    "repeat",
    "rpad",
    "rtrim",
    "rtrim1",
    "text_char",
    "text_concat_ws",
    "text_format",
    "text_format_nv",
    "text_left",
    "text_name",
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
    "time_part",
    "timestamp_part",
    "timestamp_trunc",
    "timestamp_zone",
    "timestamptz_mi_interval_at_zone",
    "timestamptz_pl_interval_at_zone",
    "timestamptz_trunc",
    "timestamptz_trunc_zone",
    "timestamptz_zone",
    "timetz_part",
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
    "nameeq",
    "nameeqtext",
    "namelike",
    "namene",
    "namenetext",
    "namenlike",
    "replace_text",
    "split_part",
    "text_starts_with",
    "text_to_array",
    "text_to_array_null",
    "texteq",
    "texteqname",
    "textlike",
    "textne",
    "textnename",
    "textnlike",
    "textpos",
];

/// The type of the values type `t` holds: an array's elements, the bounds of a
/// range or of a multirange's; any other's is itself.
fn element(catalog: &PgCatalog, t: PgTypeOid) -> PgTypeOid {
    if let Some(e) = builtin_types(catalog).find(|e| e.typarray == Some(t)) {
        return element(catalog, e.oid);
    }
    catalog
        .pg_range()
        .values()
        .find(|r| r.rngtypid == t || r.rngmultitypid == Some(t))
        .map_or(t, |r| r.rngsubtype)
}

/// `pg_type.oid` of `"any"`.
const ANY: u32 = 2276;

/// The names of [`TYPES`] and of the arrays of them.
fn carried_types(catalog: &PgCatalog) -> BTreeMap<PgTypeOid, &str> {
    let arrays: HashSet<PgTypeOid> = builtin_types(catalog)
        .filter(|t| TYPES.contains(&t.typname.as_str()))
        .filter_map(|t| t.typarray)
        .collect();
    builtin_types(catalog)
        .filter(|t| TYPES.contains(&t.typname.as_str()) || arrays.contains(&t.oid))
        .map(|t| (t.oid, t.typname.as_str()))
        .collect()
}

fn builtin_types(catalog: &PgCatalog) -> impl Iterator<Item = &PgType> {
    const PG_CATALOG: u32 = 11;
    catalog
        .pg_type()
        .values()
        .filter(|t| t.typnamespace.get() == PG_CATALOG)
}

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
    let excluded: HashSet<&str> = EXCLUDED
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    let types = carried_types(catalog);
    let type_name = |t| {
        types
            .get(&t)
            .copied()
            .filter(|t| !VALUE_UNKNOWN.contains(&t.trim_start_matches('_')))
    };
    let collatable =
        |t: &str| ["text", "varchar", "bpchar", "name"].contains(&t.trim_start_matches('_'));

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
        // `"any"`: a value of any type the evaluator carries.
        let args: Option<Vec<&str>> = p
            .proargtypes
            .iter()
            .map(|t| match type_name(*t) {
                None if t.get() == ANY => Some("any"),
                name => name,
            })
            .collect();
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
        "# The types whose values the evaluator carries: `type`, pg_type.oid, its name,\n\
         # and the type of the values it holds (an array's elements, a range's bounds),\n\
         # or itself.\n\
         # The functions it may run: pg_proc.oid, prosrc(arguments), result, the\n\
         # collations it may run under (any, a deterministic one, or C only), and its\n\
         # volatility.\n\
         # Generated by `cargo run -p typedpg_seed -- allowed`. Do not edit.\n",
    );
    for (oid, name) in &types {
        writeln!(
            out,
            "type {} {name} {}",
            oid.get(),
            element(catalog, *oid).get()
        )
        .expect("writing to a string");
    }
    for line in lines.values() {
        writeln!(out, "{line}").expect("writing to a string");
    }
    out
}
