//! Differential test of the functions the evaluator runs
//! (`src/eval/allowed.txt`): each one, over edge values and random ones
//! (fixed seed), gives what the same call gives on a real PostgreSQL —
//! text, NULL, or SQLSTATE and message. A listed function no case gets a
//! value from fails the test: a function enters the list proven.
//!
//! `scripts/run-pg-sanity.sh eval_oracle` runs it.
#![cfg(feature = "pg_sanity")]

use std::collections::BTreeMap;
use std::sync::LazyLock;

use postgres::{Client, NoTls};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};
use typedpg_analyzer::PgCatalog;
use typedpg_pg_query::eval::{self, DateOrder, DateStyle, IntervalStyle, Outcome, Session};

const SEED: u64 = 0x7065_6470;

/// Calls a function of several arguments gets, beyond its edge values alone.
const CALLS: usize = 160;

/// Arguments the generator is unlikely to come up with together.
const EXTRA: &[(&str, &[&str])] = &[
    // Along the axes, where a distance is the same under every libm.
    ("lseg_interpt", &["[(0,0),(2,0)]", "[(1,-1),(1,1)]"]),
    ("close_lseg", &["[(0,0),(2,0)]", "[(1,-1),(1,1)]"]),
    ("extract_date", &["year", "2024-02-29"]),
    ("text_format", &["%s, %I: %L", "1", "a b", "t"]),
    ("text_format", &["%3$s %1$s %%", "1", "a b", "t"]),
    ("text_format", &["%-5s|%5s|%*s", "1", "a", "t"]),
    ("text_format", &["%s %s %s %s", "1", "a", "t"]),
    ("text_format", &["%x", "a"]),
    ("text_format_nv", &["100%%"]),
    ("text_format_nv", &["%s"]),
    ("parse_ident", &["\"A b\".c", "t"]),
    ("parse_ident", &["a.b c", "f"]),
    ("regexp_substr", &["foobarbaz", "b(..)", "1", "2", "i", "1"]),
    (
        "regexp_substr_no_subexpr",
        &["foobarbaz", "b..", "1", "2", "i"],
    ),
    (
        "regexp_instr",
        &["foobarbaz", "b(..)", "1", "1", "0", "i", "1"],
    ),
    (
        "regexp_instr_no_subexpr",
        &["foobarbaz", "b..", "1", "1", "1", "i"],
    ),
    ("binary_encode", &[r"\x616263", "base64"]),
    ("binary_encode", &[r"\x616263", "hex"]),
    ("binary_encode", &[r"\x00ff5c", "escape"]),
    ("binary_decode", &["YWJj", "base64"]),
    ("binary_decode", &["YWJ", "base64"]),
    ("binary_decode", &["6g", "hex"]),
    ("bytea_uuid", &[r"\x5b30857f0bfa48b5ac0b5c64e28078d1"]),
    ("json_object_field", &[r#"{"a": [1,  2]}"#, "a"]),
    ("range_constructor3", &["1", "2", "[]"]),
    ("range_constructor3", &["1", "2", "["]),
    ("range_constructor3", &["2024-01-01", "2024-02-01", "(]"]),
    (
        "range_constructor3",
        &["2024-01-01 00:00:00", "2024-02-01 00:00:00", "()"],
    ),
    (
        "range_constructor3",
        &["2024-01-01 00:00:00+00", "2024-02-01 00:00:00+00", "()"],
    ),
    ("extract_date", &["EPOCH", "1969-12-31"]),
    ("extract_date", &["isoyear", "2021-01-03"]),
    ("extract_date", &["hour", "2021-01-03"]),
    ("extract_date", &["julian", "0001-01-01 BC"]),
    ("extract_date", &["century", "-infinity"]),
    ("make_date", &["2024", "2", "29"]),
    ("make_date", &["2023", "2", "29"]),
    ("make_date", &["-44", "3", "15"]),
    ("make_date", &["0", "1", "1"]),
    ("unistr", &[r"\0041 \+000042 \u00e9 \\"]),
    ("unistr", &[r"\D83D\DE00"]),
    ("unistr", &[r"\D83D"]),
    ("width_bucket_numeric", &["5.35", "0.024", "10.06", "5"]),
    ("width_bucket_numeric", &["5", "10", "0", "4"]),
    ("textlike", &["abc", r"a\"]),
    ("textlike", &["a%c", r"a\%c"]),
    ("like_escape", &["a#%", "#"]),
    ("like_escape", &["a", "ab"]),
    ("split_part", &["a,b,c", ",", "-1"]),
    ("split_part", &["a,b,c", ",", "0"]),
    ("text_substr", &["thomas", "2", "-1"]),
    ("text_substr", &["thomas", "-1", "4"]),
    ("text_substr", &["thomas", "2147483647", "2147483647"]),
    ("repeat", &["ab", "3"]),
    ("repeat", &["ab", "2147483647"]),
    ("lpad", &["hi", "7", "xy"]),
    ("numeric_div", &["1", "3"]),
    ("numeric_div", &["1e-1000", "7e500"]),
    ("numeric_sqrt", &["2"]),
    ("numeric_fac", &["40"]),
    ("chr", &["55296"]),
    ("chr", &["1114112"]),
    ("extract_time", &["minute", "23:59:59.999999"]),
    ("extract_timetz", &["timezone_hour", "12:00:00-03:30"]),
    ("extract_timestamp", &["epoch", "1969-12-31 23:59:59.5"]),
    ("extract_timestamp", &["week", "2021-01-03 00:00:00"]),
    ("extract_timestamptz", &["day", "2024-02-29 23:30:00+00"]),
    (
        "extract_timestamptz",
        &["timezone", "2024-02-29 23:30:00+00"],
    ),
    ("extract_interval", &["epoch", "P1Y2M3DT4H5M6.7S"]),
    ("extract_interval", &["month", "infinity"]),
    ("interval_trunc", &["day", "P1Y2M3DT4H5M6.7S"]),
    ("timestamp_trunc", &["quarter", "2024-02-29 23:30:00"]),
    ("timestamptz_trunc", &["day", "2024-02-29 23:30:00+00"]),
    (
        "timestamptz_trunc_zone",
        &["day", "2024-02-29 23:30:00+00", "Etc/GMT-2"],
    ),
    ("timestamp_zone", &["-03", "2024-02-29 23:30:00"]),
    ("timestamp_zone", &["EST", "2024-02-29 23:30:00"]),
    ("timestamp_zone", &["nowhere", "2024-02-29 23:30:00"]),
    ("timestamptz_zone", &["UTC", "2024-02-29 23:30:00+00"]),
    ("timestamptz_zone", &["+05:30", "2024-02-29 23:30:00+00"]),
    ("timetz_zone", &["EST", "23:30:00+00"]),
    ("timestamp_izone", &["PT-3H", "2024-02-29 23:30:00"]),
    ("timestamptz_izone", &["PT-3H", "2024-02-29 23:30:00+00"]),
    ("timestamptz_izone", &["P1D", "2024-02-29 23:30:00+00"]),
    ("timetz_izone", &["PT-3H", "23:30:00+00"]),
    (
        "timestamptz_pl_interval_at_zone",
        &["2024-02-29 23:30:00+00", "P1M", "UTC"],
    ),
    (
        "timestamptz_mi_interval_at_zone",
        &["2024-02-29 23:30:00+00", "P1M", "Etc/GMT+3"],
    ),
    ("date_pl_interval", &["2024-01-31", "P1M"]),
    (
        "timestamp_bin",
        &["PT15M", "2024-02-11 15:44:17", "2001-01-01 00:00:00"],
    ),
    (
        "timestamptz_bin",
        &["PT15M", "2024-02-11 15:44:17+00", "2001-01-01 00:00:00+00"],
    ),
];

/// Edge values of type `t`: a container's hold those of its elements.
fn edges(t: &str) -> Vec<String> {
    let all = |values: &[&str]| values.iter().map(|v| (*v).to_owned()).collect();
    if let Some(elem) = t.strip_prefix('_') {
        let elems: Vec<String> = edges(elem).iter().map(|v| in_container(v)).collect();
        let (a, b) = (&elems[0], &elems[elems.len() / 2]);
        let d = if elem == "box" { ';' } else { ',' };
        let mut values: Vec<String> = all(&["{}", "{NULL}"]);
        values.push(format!("{{{}}}", elems.join(&d.to_string())));
        values.push(format!("{{{a}{d}NULL{d}{b}}}"));
        values.push(format!("[0:1]={{{b}{d}{a}}}"));
        values.push(format!("{{{{{a}{d}{b}}}{d}{{{b}{d}{a}}}}}"));
        return values;
    }
    if let Some((_, sub)) = RANGES.iter().find(|(r, _)| *r == t) {
        let bounds = edges(sub);
        let (low, high) = (in_container(&bounds[0]), in_container(&bounds[1]));
        let mut values: Vec<String> = all(&["empty", "(,)"]);
        for (a, b) in [(&low, &high), (&high, &low), (&low, &low)] {
            values.push(format!("[{a},{b})"));
            values.push(format!("({a},{b}]"));
            values.push(format!("[{a},{b}]"));
        }
        values.extend(bounds.iter().map(|b| format!("[{},)", in_container(b))));
        values.push(format!("(,{high})"));
        // (Those whose bounds are the wrong way around.)
        values.retain(|v| reads(t, v));
        return values;
    }
    if let Some(range) = t.strip_suffix("multirange") {
        let ranges = edges(&format!("{range}range"));
        let mut values: Vec<String> = all(&["{}"]);
        values.extend(ranges.iter().map(|r| format!("{{{r}}}")));
        values.push(format!("{{{}}}", ranges[ranges.len() - 2..].join(",")));
        return values;
    }
    all(scalar_edges(t))
}

/// The OIDs of the built-in types.
static TYPES: LazyLock<BTreeMap<String, u32>> = LazyLock::new(|| {
    PgCatalog::new()
        .unwrap()
        .pg_type()
        .values()
        .filter(|t| t.typnamespace.get() == 11)
        .map(|t| (t.typname.clone(), t.oid.get()))
        .collect()
});

/// Whether `value` is one of type `t`.
fn reads(t: &str, value: &str) -> bool {
    let read = eval::input(&Session::default(), TYPES[t], None, value);
    matches!(read, Outcome::Value(_))
}

/// `value` quoted as an element of an array or a bound of a range.
fn in_container(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', r"\\").replace('"', r#"\""#))
}

const RANGES: &[(&str, &str)] = &[
    ("int4range", "int4"),
    ("int8range", "int8"),
    ("numrange", "numeric"),
    ("daterange", "date"),
    ("tsrange", "timestamp"),
    ("tstzrange", "timestamptz"),
];

fn scalar_edges(t: &str) -> &'static [&'static str] {
    match t {
        "bytea" => &[r"\x", r"\x00", r"\x616263", r"\xdeadbeef", r"\xff", r"\x25"],
        "name" => &[
            "",
            "a",
            "abc",
            "ABC def",
            "héllo",
            "a_name_of_more_than_sixty_three_bytes_is_cut_to_sixty_three_bytes",
        ],
        "refcursor" => &["", "abc"],
        "int2vector" => &["1 2", "", "-1 32767"],
        "oidvector" => &["1 2", "", "4294967295", "1 2 3"],
        "oid" | "xid" | "cid" => &["1", "0", "2147483648", "4294967295"],
        "money" => &["1.50", "-3", "$1,234.567", "(2)", "92233720368547758.08"],
        "aclitem" => &[
            "=r/postgres",
            "postgres=ar*w/postgres",
            "group \"postgres\"=U/postgres",
        ],
        "oid8" | "xid8" => &["1", "0", "4294967296", "18446744073709551615"],
        "tid" => &["(0,0)", "(0,1)", "(4294967295,65535)"],
        "json" | "jsonb" => &[
            r#"{"a": 1}"#,
            "null",
            "true",
            "1.50",
            "-1e3",
            r#""x""#,
            "[]",
            "{}",
            r#"[1, 2, null, "a", {"a": [1]}]"#,
            r#"{"b": {"a": [true, 1.50]}, "a": null, "a": "é\u00e9\n"}"#,
        ],
        "point" => &[
            "(0,0)",
            "(1.5,-2)",
            "(3,4)",
            "(1e300,1e-300)",
            "(NaN,1)",
            "(Infinity,0)",
        ],
        "lseg" => &[
            "[(0,0),(1,1)]",
            "[(1,0),(1,5)]",
            "[(0,3),(4,0)]",
            "[(2,2),(2,2)]",
        ],
        "path" => &["((0,0),(1,1),(2,0))", "[(0,0),(3,4)]", "((1,1))"],
        "box" => &["(1,1),(0,0)", "(3,4),(-1,-1)", "(2,2),(2,2)", "(9,9),(5,5)"],
        "polygon" => &[
            "((0,0),(4,0),(4,4),(0,4))",
            "((1,1),(2,2),(3,1))",
            "((1,1))",
        ],
        "line" => &["{1,-1,0}", "{0,-1,2}", "{-1,0,3}", "{2.5,-1,1}"],
        "circle" => &["<(0,0),1>", "<(3,4),5>", "<(1,1),0>", "<(1,2),0.5>"],
        "inet" => &[
            "10.1.2.3/8",
            "192.168.1.5",
            "0.0.0.0/0",
            "255.255.255.255",
            "::1",
            "2001:db8::1/64",
            "::ffff:1.2.3.4",
        ],
        "cidr" => &[
            "10.0.0.0/8",
            "192.168.1.0/24",
            "1.2.3.4/32",
            "::/0",
            "2001:db8::/32",
        ],
        "macaddr" => &[
            "08:00:2b:01:02:03",
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
        ],
        "macaddr8" => &[
            "08:00:2b:ff:fe:01:02:03",
            "00:00:00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff:ff:ff",
        ],
        "float4" => &[
            "0",
            "1",
            "-0",
            "0.1",
            "-2.5",
            "1.5",
            "2.5",
            "1e10",
            "3.4028235e+38",
            "1e-45",
            "NaN",
            "Infinity",
            "-Infinity",
            "32767.5",
            "2147483648",
        ],
        "float8" => &[
            "0",
            "1",
            "-0",
            "0.1",
            "-2.5",
            "1.5",
            "2.5",
            "1e10",
            "1.7976931348623157e+308",
            "5e-324",
            "NaN",
            "Infinity",
            "-Infinity",
            "32767.5",
            "2147483647.5",
            "9223372036854775807",
            "123456789.123456789",
        ],
        "bit" | "varbit" => &[
            "1010",
            "",
            "1",
            "0",
            "11111111",
            "101010101010101010101010101010101",
        ],
        "uuid" => &[
            "00000000-0000-0000-0000-000000000000",
            "ffffffff-ffff-ffff-ffff-ffffffffffff",
            "5b30857f-0bfa-48b5-ac0b-5c64e28078d1",
            "01890a5d-ac96-774b-bcce-b302099a8057",
            "c232ab00-9414-11ec-b3c8-9f6bdeced846",
        ],
        "pg_lsn" => &["0/00000000", "16/B374D848", "FFFFFFFF/FFFFFFFF"],
        "tsvector" => &[
            "'a' 'b'",
            "",
            "'cat':3 'fat':2,4B 'rat':1A",
            "'a':1 'it''s':2C",
        ],
        "tsquery" => &[
            "'a'",
            "",
            "'a' & 'b'",
            "!'a' | 'b':*",
            "'fat' <-> 'cat'",
            "'rat':A",
        ],
        "jsonpath" => &["$", "$.\"a\"[*]", "strict $.\"a\"?(@ > 1)", "($.\"a\" + 1)"],
        "txid_snapshot" | "pg_snapshot" => &["1:1:", "10:20:10,14,15", "1:9223372036854775807:"],
        "pg_ndistinct" => &[r#"[{"attributes": [1, 2], "ndistinct": 5}]"#],
        "pg_dependencies" => &[r#"[{"attributes": [1], "dependency": 2, "degree": 1.000000}]"#],
        "bool" => &["t", "f"],
        "int2" => &["0", "1", "-1", "7", "32767", "-32768"],
        "int4" => &["0", "1", "-1", "2", "5", "31", "2147483647", "-2147483648"],
        "int8" => &[
            "0",
            "1",
            "-1",
            "3",
            "2147483648",
            "9223372036854775807",
            "-9223372036854775808",
        ],
        "numeric" => &[
            "0",
            "0.00",
            "1",
            "-1",
            "1.10",
            "-2.5",
            "0.5",
            "1.5",
            "NaN",
            "Infinity",
            "-Infinity",
            "32767.5",
            "2147483647.4",
            "99999999999999999999.9999",
            "1e-30",
            "1e130",
        ],
        "text" | "varchar" => &[
            "",
            "a",
            "abc",
            "ABC def",
            "  a b  ",
            "héllo Ünï",
            "a%",
            "_b_",
            r"\",
            "it's",
            "日本語",
            "😀",
            "12.5",
        ],
        "bpchar" => &["", "a", "a  ", "abc", "É ", "  x"],
        "char" => &["", "a", "Z", " ", r"\351"],
        "date" => &[
            "2000-01-01",
            "2024-02-29",
            "1999-12-31",
            "0001-01-01",
            "4714-11-24 BC",
            "5874897-12-31",
            "infinity",
            "-infinity",
        ],
        "time" => &["00:00:00", "12:34:56.789", "23:59:59.999999", "24:00:00"],
        "timetz" => &[
            "00:00:00+00",
            "12:34:56.789-03",
            "23:59:59.999999+05:30",
            "24:00:00-15:59:59",
        ],
        "timestamp" => &[
            "2000-01-01 00:00:00",
            "2024-02-29 23:30:00",
            "1999-12-31 23:59:59.999999",
            "4714-11-24 00:00:00 BC",
            "294276-12-31 23:59:59.999999",
            "infinity",
            "-infinity",
        ],
        "timestamptz" => &[
            "2000-01-01 00:00:00+00",
            "2024-02-29 23:30:00+00",
            "1999-12-31 23:59:59.999999+00",
            "4714-11-24 00:00:00+00 BC",
            "294276-12-31 23:59:59.999999+00",
            "infinity",
            "-infinity",
        ],
        "interval" => &[
            "PT0S",
            "P1D",
            "P-1D",
            "P1M",
            "P1Y2M3DT4H5M6.7S",
            "P1M-30DT-24H",
            "PT-0.000001S",
            "P178956970Y7M",
            "infinity",
            "-infinity",
        ],
        other => panic!("no values of type {other}"),
    }
}

fn random(t: &str, rng: &mut StdRng) -> String {
    let integer = |rng: &mut StdRng, bits: u32| {
        // As many small numbers as large ones.
        let bits = rng.random_range(1..bits);
        let v = rng.random_range(0..(1i64 << bits));
        if rng.random_bool(0.3) { -v } else { v }
    };
    match t {
        "bool" => if rng.random_bool(0.5) { "t" } else { "f" }.to_owned(),
        "int2" => integer(rng, 15).to_string(),
        "int4" => integer(rng, 31).to_string(),
        "int8" => integer(rng, 63).to_string(),
        "numeric" => {
            let digits = |max: u32, rng: &mut StdRng| -> String {
                (0..rng.random_range(0..max))
                    .map(|_| char::from(b'0' + rng.random_range(0..10u8)))
                    .collect()
            };
            let sign = if rng.random_bool(0.3) { "-" } else { "" };
            let (int, frac) = (digits(25, rng), digits(12, rng));
            format!("{sign}0{int}.{frac}0")
        }
        "text" | "varchar" | "bpchar" => {
            const ALPHABET: &[char] = &[
                'a', 'b', 'c', 'A', 'B', 'z', '0', '9', ' ', '%', '_', '\\', '\'', '"', ',', '.',
                '-', '\t', '\n', 'é', 'ß', 'İ', '日', '\u{301}', '😀',
            ];
            (0..rng.random_range(0..12))
                .map(|_| *ALPHABET.choose(rng).unwrap())
                .collect()
        }
        "char" => char::from(rng.random_range(0x20..0x7fu8)).to_string(),
        "date" => random_date(rng),
        "time" => random_time(rng),
        "timetz" => format!(
            "{}{:+03}:{:02}",
            random_time(rng),
            rng.random_range(-15..15),
            rng.random_range(0..60)
        ),
        "timestamp" => format!("{} {}", random_date(rng), random_time(rng)),
        "timestamptz" => format!("{} {}+00", random_date(rng), random_time(rng)),
        "interval" => format!(
            "P{}M{}DT{}.{:06}S",
            rng.random_range(-40..40),
            rng.random_range(-400..400),
            rng.random_range(-200_000..200_000),
            rng.random_range(0..1_000_000)
        ),
        "float4" => rng.random::<f32>().to_string(),
        "float8" => format!(
            "{:e}",
            (rng.random::<f64>() - 0.5) * 10f64.powi(rng.random_range(-20..20))
        ),
        "oid" | "xid" | "cid" => rng.random_range(0..=u32::MAX).to_string(),
        "bytea" => {
            let bytes = (0..rng.random_range(0..9)).map(|_| format!("{:02x}", rng.random::<u8>()));
            format!(r"\x{}", bytes.collect::<String>())
        }
        "bit" | "varbit" => (0..rng.random_range(0..40))
            .map(|_| if rng.random_bool(0.5) { '1' } else { '0' })
            .collect(),
        "inet" => format!(
            "{}.{}.{}.{}/{}",
            rng.random::<u8>(),
            rng.random::<u8>(),
            rng.random::<u8>(),
            rng.random::<u8>(),
            rng.random_range(0..33)
        ),
        "uuid" => {
            let digits = format!("{:032x}", rng.random::<u128>());
            format!(
                "{}-{}-{}-{}-{}",
                &digits[..8],
                &digits[8..12],
                &digits[12..16],
                &digits[16..20],
                &digits[20..]
            )
        }
        "point" => format!("({},{})", random("float8", rng), random("float8", rng)),
        "box" => format!("{},{}", random("point", rng), random("point", rng)),
        "lseg" => format!("[{},{}]", random("point", rng), random("point", rng)),
        "path" => format!("[{},{}]", random("point", rng), random("point", rng)),
        "polygon" => format!(
            "({},{},{})",
            random("point", rng),
            random("point", rng),
            random("point", rng)
        ),
        "circle" => format!("<{},{}>", random("point", rng), rng.random::<f64>()),
        other => edges(other).choose(rng).unwrap().clone(),
    }
}

fn random_date(rng: &mut StdRng) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        rng.random_range(1..9999),
        rng.random_range(1..13),
        rng.random_range(1..29)
    )
}

fn random_time(rng: &mut StdRng) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:06}",
        rng.random_range(0..24),
        rng.random_range(0..60),
        rng.random_range(0..60),
        rng.random_range(0..1_000_000)
    )
}

/// Units and zones, for the functions that take one with a date or time.
const UNITS: &[&str] = &[
    "microseconds",
    "second",
    "minute",
    "hour",
    "day",
    "week",
    "month",
    "quarter",
    "year",
    "decade",
    "century",
    "millennium",
    "dow",
    "isodow",
    "doy",
    "isoyear",
    "julian",
    "epoch",
    "timezone",
    "timezone_m",
    "UTC",
    "utc",
    "EST",
    "msk",
    "-3",
    "Etc/GMT+3",
    "America/Sao_Paulo",
    "<+05>-5",
    "EST5EDT",
    "nowhere",
];

/// A listed function.
#[derive(Clone)]
struct Function {
    oid: u32,
    prosrc: String,
    args: Vec<String>,
    ret: String,
    stable: bool,
}

fn listed() -> Vec<Function> {
    include_str!("../src/eval/allowed.txt")
        .lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with("type "))
        .map(|l| {
            let words: Vec<&str> = l.split(' ').collect();
            let [oid, signature, ret, _, volatility] = words[..] else {
                panic!("allowed.txt: {l}");
            };
            let (prosrc, args) = signature.trim_end_matches(')').split_once('(').unwrap();
            Function {
                oid: oid.parse().unwrap(),
                prosrc: prosrc.to_owned(),
                args: args
                    .split(',')
                    .filter(|a| !a.is_empty())
                    .map(str::to_owned)
                    .collect(),
                ret: ret.to_owned(),
                stable: volatility == "stable",
            }
        })
        .collect()
}

type Args = Vec<Option<String>>;

/// What the `"any"` argument of a function is given: one value, or several
/// for a variadic one.
const ANY: &[&[&str]] = &[
    &["text"],
    &["int4", "text", "bool"],
    &["numeric", "bpchar", "date", "float8"],
    &["timestamptz", "interval", "_int4", "bytea"],
];

/// `f` over arguments of known types.
fn over_types(f: Function, variadic: bool) -> Vec<Function> {
    let Some(at) = f.args.iter().position(|a| a == "any") else {
        return vec![f];
    };
    ANY.iter()
        .map(|types| {
            let types = if variadic { types } else { &types[..1] };
            let types = types.iter().map(|t| (*t).to_owned());
            let mut args = f.args.clone();
            args.splice(at..=at, types);
            Function { args, ..f.clone() }
        })
        .collect()
}

/// The calls `f` is compared over.
fn calls(f: &Function, strict: bool, rng: &mut StdRng) -> Vec<Args> {
    let mut calls: Vec<Args> = EXTRA
        .iter()
        .filter(|(prosrc, args)| *prosrc == f.prosrc && args.len() == f.args.len())
        .map(|(_, args)| args.iter().map(|a| Some((*a).to_owned())).collect())
        .collect();
    match f.args.as_slice() {
        [] => calls.push(vec![]),
        [t] => {
            calls.extend(edges(t).into_iter().map(|v| vec![Some(v)]));
            calls.extend((0..CALLS / 4).map(|_| vec![Some(random(t, rng))]));
        }
        args => {
            let values: Vec<Vec<String>> = args.iter().map(|t| edges(t)).collect();
            calls.extend((0..CALLS).map(|_| {
                let times = args.iter().any(|t| t.contains("time") || t == "interval");
                args.iter()
                    .zip(&values)
                    .map(|(t, values)| {
                        Some(if times && t == "text" {
                            (*UNITS.choose(rng).unwrap()).to_owned()
                        } else if rng.random_bool(0.7) {
                            values.choose(rng).unwrap().clone()
                        } else {
                            random(t, rng)
                        })
                    })
                    .collect()
            }));
        }
    }
    // A strict function never sees a NULL.
    if !strict {
        let nulls: Vec<Args> = calls
            .iter()
            .take(20)
            .flat_map(|call| {
                (0..call.len()).map(move |i| {
                    let mut call = call.clone();
                    call[i] = None;
                    call
                })
            })
            .collect();
        calls.extend(nulls);
    }
    calls.sort();
    calls.dedup();
    calls
}

fn quoted(s: &str) -> String {
    format!("E'{}'", s.replace('\\', r"\\").replace('\'', r"\'"))
}

fn type_name(t: &str) -> String {
    format!("pg_catalog.\"{t}\"")
}

/// `value` as a constant of type `t`, read under collation C.
fn constant(t: &str, value: Option<&str>) -> String {
    let literal = value.map_or("NULL".to_owned(), quoted);
    let collate = if ["text", "varchar", "bpchar"].contains(&t) {
        " COLLATE pg_catalog.\"C\""
    } else {
        ""
    };
    format!("{literal}::{}{collate}", type_name(t))
}

/// What the server gives for each expression.
fn on_server(client: &mut Client, expressions: &[String]) -> Vec<Outcome> {
    client
        .query(
            // (`"char"` holds a byte: its text may be no UTF-8.)
            "SELECT textsend((r).value), (r).sqlstate, (r).message, (r).detail FROM (
                 SELECT i, pg_temp.evaluate(q) AS r FROM unnest($1::text[]) WITH ORDINALITY u(q, i)
             ) s ORDER BY i",
            &[&expressions],
        )
        .expect("the server evaluates every case")
        .into_iter()
        .map(|row| match row.get::<_, Option<String>>(1) {
            Some(sqlstate) => Outcome::Error(eval::EvalError {
                sqlstate,
                message: row.get(2),
                detail: Some(row.get::<_, String>(3)).filter(|d| !d.is_empty()),
            }),
            None => match row.get::<_, Option<Vec<u8>>>(0).map(String::from_utf8) {
                None => Outcome::Null,
                Some(Ok(value)) => Outcome::Value(value),
                Some(Err(_)) => Outcome::Unknown,
            },
        })
        .collect()
}

/// The settings of `client`'s session, which nothing it is asked changes.
fn set(client: &mut Client, session: &Session) {
    let style = match session.date_style {
        DateStyle::Iso => "ISO",
        DateStyle::Sql => "SQL",
        DateStyle::Postgres => "Postgres",
        DateStyle::German => "German",
    };
    let order = match session.date_order {
        DateOrder::Mdy => "MDY",
        DateOrder::Dmy => "DMY",
        DateOrder::Ymd => "YMD",
    };
    let interval = match session.interval_style {
        IntervalStyle::Postgres => "postgres",
        IntervalStyle::PostgresVerbose => "postgres_verbose",
        IntervalStyle::SqlStandard => "sql_standard",
        IntervalStyle::Iso8601 => "iso_8601",
    };
    let zone = session.timezone.as_deref().expect("a zone");
    client
        .batch_execute(&format!(
            "SET DateStyle = {style}, {order}; SET IntervalStyle = {interval};
             SET TimeZone = '{zone}'; SET extra_float_digits = {};
             SET bytea_output = {};",
            session.float_digits,
            if session.bytea_escape {
                "escape"
            } else {
                "hex"
            }
        ))
        .expect("the session's settings");
}

/// `outcome` with its value as `session` prints it.
fn printed(session: &Session, t: u32, outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Value(v) => eval::output(session, t, &v),
        other => other,
    }
}

fn connect() -> Client {
    let url = std::env::var("POSTGRES_URL").expect("POSTGRES_URL (scripts/run-pg-sanity.sh)");
    let mut client = Client::connect(&url, NoTls).expect("the server");
    client
        .batch_execute(
            "SET jit = off;
             CREATE TYPE pg_temp.result AS (value text, sqlstate text, message text, detail text);
             CREATE FUNCTION pg_temp.evaluate(q text) RETURNS pg_temp.result LANGUAGE plpgsql AS $$
             DECLARE r pg_temp.result;
             BEGIN
                 EXECUTE 'SELECT CASE WHEN x IS NOT NULL THEN format(''%s'', x) END FROM (SELECT '
                     || q || ' AS x OFFSET 0) s' INTO r.value;
                 RETURN r;
             EXCEPTION WHEN OTHERS THEN
                 GET STACKED DIAGNOSTICS r.sqlstate = RETURNED_SQLSTATE,
                     r.message = MESSAGE_TEXT, r.detail = PG_EXCEPTION_DETAIL;
                 RETURN r;
             END $$;",
        )
        .expect("the server's side");
    client
}

/// Report the cases the two sides disagree on. What the evaluator leaves
/// unknown isn't asked: a budget it exceeds may be the server's gigabyte.
fn compare(cases: &[(String, Outcome)], client: &mut Client) -> Vec<String> {
    let known: Vec<&(String, Outcome)> = cases
        .iter()
        .filter(|(_, o)| *o != Outcome::Unknown)
        .collect();
    let expressions: Vec<String> = known.iter().map(|(e, _)| e.clone()).collect();
    known
        .iter()
        .zip(on_server(client, &expressions))
        .filter(|((_, ours), pg)| ours != pg)
        .map(|((e, ours), pg)| format!("SELECT {e}\n  evaluator:  {ours:?}\n  PostgreSQL: {pg:?}"))
        .collect()
}

#[test]
fn eval_oracle_every_listed_function_gives_what_postgresql_does() {
    let catalog = PgCatalog::new().unwrap();
    let mut client = connect();
    let mut failures = Vec::new();
    let (mut compared, mut unknown) = (0, 0);
    let zones = ["UTC", "Etc/GMT+3", "<+05:30>-05:30"];
    let sessions = zones.map(|zone| Session {
        interval_style: IntervalStyle::Iso8601,
        timezone: Some(zone.to_owned()),
        ..Session::default()
    });
    for (i, session) in sessions.iter().enumerate() {
        set(&mut client, session);
        // (Only a stable function looks at the session.)
        for f in listed().into_iter().filter(|f| i == 0 || f.stable) {
            // Its own seed: adding a function doesn't change another's cases.
            let mut rng = StdRng::seed_from_u64(SEED ^ u64::from(f.oid));
            let row = catalog
                .pg_proc()
                .values()
                .find(|p| p.oid.get() == f.oid)
                .expect("a function of the catalog");
            let ret = TYPES[f.ret.as_str()];
            let variadic = row.provariadic.map(|t| t.get());
            let any = variadic == Some(TYPES["any"]);
            let (oid, prosrc) = (f.oid, f.prosrc.clone());
            let cases: Vec<(String, Outcome)> = over_types(f, any)
                .into_iter()
                .flat_map(|f| {
                    let calls = calls(&f, row.proisstrict, &mut rng);
                    calls.into_iter().map(move |call| (f.clone(), call))
                })
                .map(|(f, call)| {
                    let args: Vec<(u32, Option<&str>)> = f
                        .args
                        .iter()
                        .zip(&call)
                        .map(|(t, v)| (TYPES[t.as_str()], v.as_deref()))
                        .collect();
                    let mut written: Vec<String> = f
                        .args
                        .iter()
                        .zip(&call)
                        .map(|(t, v)| constant(t, v.as_deref()))
                        .collect();
                    if variadic.is_some_and(|_| !any)
                        && let Some(last) = written.last_mut()
                    {
                        last.insert_str(0, "VARIADIC ");
                    }
                    (
                        format!("pg_catalog.\"{}\"({})", row.proname, written.join(", ")),
                        printed(session, ret, eval::call(session, f.oid, ret, &args)),
                    )
                })
                .collect();
            compared += cases.iter().filter(|(_, o)| *o != Outcome::Unknown).count();
            unknown += cases.iter().filter(|(_, o)| *o == Outcome::Unknown).count();
            if !cases.iter().any(|(_, o)| matches!(o, Outcome::Value(_))) {
                failures.push(format!(
                    "{} ({}): no case gives a value; add one to EXTRA, or drop it from the list",
                    prosrc, oid
                ));
            }
            // (A few of each: one broken function hides no other.)
            failures.extend(
                compare(&cases, &mut client)
                    .into_iter()
                    .take(3)
                    .map(|f| format!("{f}\n  TimeZone:   {}", zones[i])),
            );
        }
    }
    eprintln!("{compared} calls compared, {unknown} left unknown");
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn eval_oracle_literals_are_read_as_postgresql_does() {
    const TEXTS: &[&str] = &[
        "",
        " ",
        "0",
        "-0",
        "+1",
        " 12 ",
        "12 3",
        "0x1F",
        "0X_1f",
        "0x",
        "0b101",
        "0o17",
        "1_000",
        "1__0",
        "_1",
        "1_",
        "1.",
        ".5",
        ".",
        "1e3",
        "1E-3",
        "1e",
        "1e+",
        "1_0.0_1",
        "1_e3",
        "32768",
        "-32768",
        "-32769",
        "2147483648",
        "9223372036854775808",
        "-9223372036854775809",
        "NaN",
        " nan ",
        "inf",
        "+Infinity",
        "-INF",
        "infinit",
        "0xffffffffffffffffffff",
        "-0b11",
        "1e131072",
        "1e999999999999",
        "t",
        "TRUE",
        "tr",
        "yes",
        "y",
        "on",
        "o",
        "off",
        "of",
        "no",
        "1",
        "false x",
        " f ",
        "abc",
        "é",
        r"\101",
        r"\1011",
        "2024-02-29",
        "2023-02-29",
        "2024-13-01",
        "0000-01-01",
    ];
    let mut client = connect();
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut texts: Vec<String> = TEXTS.iter().map(|t| (*t).to_owned()).collect();
    texts.extend((0..400).map(|_| {
        (0..rng.random_range(1..7))
            .map(|_| *b"0123456789+-._eExbo aNfty".choose(&mut rng).unwrap() as char)
            .collect()
    }));
    texts.extend(written("literals"));
    let mut failures = Vec::new();
    let (mut compared, mut unknown) = (0, 0);
    let session = Session {
        interval_style: IntervalStyle::Iso8601,
        ..Session::default()
    };
    set(&mut client, &session);
    for t in carried() {
        let oid = TYPES[&t];
        // Its own values, whole and broken.
        let mut texts = texts.clone();
        for value in edges(&t) {
            texts.extend((0..12).map(|_| broken(&value, &mut rng)));
            texts.push(value);
        }
        texts.sort();
        texts.dedup();
        let cases: Vec<(String, Outcome)> = texts
            .iter()
            .map(|text| {
                (
                    constant(&t, Some(text)),
                    eval::input(&session, oid, None, text),
                )
            })
            .collect();
        compared += cases.iter().filter(|(_, o)| *o != Outcome::Unknown).count();
        unknown += cases.iter().filter(|(_, o)| *o == Outcome::Unknown).count();
        failures.extend(compare(&cases, &mut client).into_iter().take(5));
    }
    eprintln!("{compared} literals compared, {unknown} left unknown");
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The types whose values the evaluator carries.
fn carried() -> Vec<String> {
    include_str!("../src/eval/allowed.txt")
        .lines()
        .filter_map(|l| l.strip_prefix("type ")?.split(' ').nth(1))
        .map(str::to_owned)
        .collect()
}

/// Texts written by hand (`eval_oracle.json`): `literals` of every type, valid
/// and not, and regular expressions (`patterns`).
fn written(kind: &str) -> Vec<String> {
    let all: BTreeMap<String, Vec<String>> =
        serde_json::from_str(include_str!("eval_oracle.json")).unwrap();
    all[kind].clone()
}

/// `value` with a character dropped, doubled or replaced.
fn broken(value: &str, rng: &mut StdRng) -> String {
    const OTHERS: &[char] = &[
        '0', '9', 'a', 'x', 'E', ' ', ',', ';', '"', '\'', '\\', '{', '}', '(', ')', '[', ']', '<',
        '>', ':', '/', '-', '.', '*', '&', '|', '!', '$', '@', '\n', 'é',
    ];
    let mut chars: Vec<char> = value.chars().collect();
    let other = *OTHERS.choose(rng).unwrap();
    if chars.is_empty() {
        return other.to_string();
    }
    let at = rng.random_range(0..chars.len());
    match rng.random_range(0..4) {
        0 => {
            chars.remove(at);
        }
        1 => chars.insert(at, chars[at]),
        2 => chars.insert(at, other),
        _ => chars[at] = other,
    }
    chars.into_iter().collect()
}

/// Numbers and bytes, printed under every setting that changes how.
#[test]
fn eval_oracle_values_are_printed_as_postgresql_does() {
    let mut client = connect();
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut failures = Vec::new();
    for (float_digits, bytea_escape) in [(-15, true), (-3, false), (0, true), (1, false), (3, true)]
    {
        let session = Session {
            float_digits,
            bytea_escape,
            ..Session::default()
        };
        set(&mut client, &session);
        for t in [
            "float4", "float8", "point", "lseg", "path", "box", "polygon", "line", "circle",
            "bytea", "_float8", "_bytea", "_point",
        ] {
            let mut texts = edges(t);
            texts.extend((0..60).map(|_| random(t, &mut rng)));
            let cases: Vec<(String, Outcome)> = texts
                .iter()
                .map(|text| {
                    (
                        constant(t, Some(text)),
                        eval::output(&session, TYPES[t], text),
                    )
                })
                .collect();
            assert!(cases.iter().all(|(_, o)| matches!(o, Outcome::Value(_))));
            failures.extend(
                compare(&cases, &mut client)
                    .into_iter()
                    .take(3)
                    .map(|f| format!("{f}\n  under {session:?}")),
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn eval_oracle_regular_expressions_fail_as_postgresql_says() {
    // regex.h, and how `regexp_replace` spells them.
    const FLAGS: &[(u32, &str)] = &[
        (0o3, "c"),
        (0o3 | 0o10, "i"),
        (0o3 | 0o40, "x"),
        (0, "b"),
        (0o4, "q"),
    ];
    let mut client = connect();
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut patterns = written("patterns");
    for pattern in patterns.clone() {
        patterns.extend((0..20).map(|_| broken(&pattern, &mut rng)));
    }
    let mut cases = Vec::new();
    for (flags, letter) in FLAGS {
        cases.extend(patterns.iter().map(|pattern| {
            let text = quoted(pattern);
            let outcome = match eval::regex_error(pattern, *flags) {
                Some(e) => Outcome::Error(e),
                None => Outcome::Value(String::new()),
            };
            (
                format!("pg_catalog.regexp_replace('', {text} COLLATE \"C\", '', '{letter}')"),
                outcome,
            )
        }));
    }
    let failures = compare(&cases, &mut client);
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures[..failures.len().min(20)].join("\n")
    );
}

/// Dates, times and intervals written every way, under the settings that
/// change how they are read and printed.
#[test]
fn eval_oracle_dates_and_times_are_read_and_printed_as_postgresql_does() {
    const TEXTS: &[&str] = &[
        "2024-02-29",
        "2023-02-29",
        "2024-13-01",
        "01/02/2024",
        "31/12/2024",
        "12/31/2024",
        "1/2/3",
        "99-1-8",
        "20240229",
        "240229",
        "2024.060",
        "2024-060",
        "J2451187",
        "Jan 8, 1999",
        "8-Jan-1999",
        "1999-Jan-08",
        "Thursday January 8 1999",
        "January 8, 99 BC",
        "0000-01-01",
        "0001-01-01 BC",
        "4714-11-23 BC",
        "5874898-01-01",
        "epoch",
        "infinity",
        "-infinity",
        "today",
        "now",
        "allballs",
        "not a date",
        "",
        " ",
        "2024-02-29 24:00",
        "2024-02-29 25:00",
        "2024-02-29T12:34:56Z",
        "2024-02-29 12:34:56.1234567",
        "2024-02-29 12:34:56+05:30",
        "2024-02-29 12:34:56-16",
        "2024-02-29 12:34 PM",
        "2024-02-29 13:34 PM",
        "2024-02-29 12:34 EST",
        "2024-02-29 12:34 EDT",
        "2024-02-29 12:34 EST DST",
        "2024-02-29 12:34 MSK",
        "2024-02-29 12:34 LMT",
        "2024-02-29 12:34 UTC+3",
        "2024-02-29 12:34 America/Sao_Paulo",
        "2024-02-29 12:34 Etc/GMT-2",
        "2024-02-29 12:34 Asia/Nowhere",
        "2024-02-29 12:34 US/Eastern",
        "2024-02-29 12:34 Japan",
        "2024-02-30 12:34 America/Sao_Paulo",
        "2024-02-29 America/Sao_Paulo",
        "2024-02-29 12:34 EST5EDT",
        "2024-02-29 12:34 XYZ4",
        "2024-02-29 12:34 foo",
        "294277-01-01",
        "294276-12-31 23:59:59.9999999",
        "12:34",
        "12:34:60",
        "12:34:61",
        "04:05 AM",
        "040506",
        "04:05-08:00",
        "040506-08",
        "04:05 America/Sao_Paulo",
        "2024-02-29 04:05 America/Sao_Paulo",
        "2024-02-29 04:05 UTC",
        "T04:05",
        "t040506.789",
        "1 day ago",
        "1 day",
        "-1 day",
        "1 year 2 months 3 days 4:05:06.7",
        "1-2 3 4:05:06",
        "-1-2 +3 -4:05:06",
        "-1 2:03:04",
        "- 1 day",
        "P1Y2M3DT4H5M6S",
        "P-1DT2H",
        "P1W",
        "P0.5M",
        "P0001-02-03T04:05:06",
        "1.5 days",
        "1.5 months",
        "0.1 years",
        "1.5 weeks ago",
        "@ 1 minute",
        "@ 1 minute ago",
        "1 mon -1 day",
        "2 decades",
        "1 fortnight",
        "1 day 1 day",
        "1",
        "1:2",
        "1:2:3.4",
        "12 34",
        "1 2:3",
        "99999999999 days",
        "178956970 years",
        "178956971 years",
        "2147483647 months 2147483647 days 9223372036854775807 us",
        "-0.5 seconds",
        "1e3 days",
        "5 days ago 3 hours",
        "ago",
        "1 day ago ago",
        "3 hours 1",
        "1 millisecond",
        "7 sec",
    ];
    const WORDS: &[&str] = &[
        "2024-02-29",
        "29/02/2024",
        "2/3/24",
        "Jan",
        "8",
        "1999",
        "24",
        "12:34",
        "1:02:03.5",
        "-1",
        "+3",
        "PM",
        "am",
        "BC",
        "EST",
        "Z",
        "+05:30",
        "-03",
        "day",
        "days",
        "month",
        "years",
        "hours",
        "ago",
        "mon",
        "sec",
        "Monday",
        "T",
        "1.5",
        "P1D",
        "J2451187",
        "DST",
        "Europe/Paris",
        "infinity",
        "epoch",
        ",",
        "@",
        "/",
        "noise",
    ];
    // An interval's type modifiers change how it is read.
    const FIELDS: &[(&str, i32)] = &[
        ("YEAR", 1 << 2),
        ("DAY", 1 << 3),
        ("HOUR", 1 << 10),
        ("YEAR TO MONTH", 1 << 1 | 1 << 2),
        ("DAY TO HOUR", 1 << 3 | 1 << 10),
        ("MINUTE TO SECOND", 1 << 11 | 1 << 12),
    ];
    let mut client = connect();
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut texts: Vec<String> = TEXTS.iter().map(|t| (*t).to_owned()).collect();
    texts.extend((0..600).map(|_| {
        let words: Vec<&str> = (0..rng.random_range(1..5))
            .map(|_| *WORDS.choose(&mut rng).unwrap())
            .collect();
        words.join(if rng.random_bool(0.9) { " " } else { "" })
    }));
    let session = |date_style, date_order, interval_style, zone: &str| Session {
        date_style,
        date_order,
        interval_style,
        timezone: Some(zone.to_owned()),
        ..Session::default()
    };
    let sessions = [
        Session::default(),
        session(
            DateStyle::Sql,
            DateOrder::Dmy,
            IntervalStyle::SqlStandard,
            "Etc/GMT+3",
        ),
        session(
            DateStyle::Postgres,
            DateOrder::Mdy,
            IntervalStyle::PostgresVerbose,
            "5.5",
        ),
        session(
            DateStyle::Postgres,
            DateOrder::Dmy,
            IntervalStyle::Iso8601,
            "GMT",
        ),
        session(
            DateStyle::German,
            DateOrder::Ymd,
            IntervalStyle::Postgres,
            "<XYZ>-1:30",
        ),
        session(
            DateStyle::Iso,
            DateOrder::Ymd,
            IntervalStyle::SqlStandard,
            "INTERVAL ''-03:00''",
        ),
    ];
    let mut failures = Vec::new();
    let (mut compared, mut unknown) = (0, 0);
    for s in &sessions {
        set(&mut client, s);
        let s = Session {
            timezone: s.timezone.as_ref().map(|z| z.replace("''", "'")),
            ..s.clone()
        };
        let mut cases = Vec::new();
        for (t, oid) in [
            ("date", 1082),
            ("time", 1083),
            ("timestamp", 1114),
            ("timestamptz", 1184),
            ("interval", 1186),
            ("timetz", 1266),
        ] {
            cases.extend(texts.iter().map(|text| {
                let read = eval::input(&s, oid, None, text);
                (constant(t, Some(text)), printed(&s, oid, read))
            }));
        }
        for (fields, range) in FIELDS {
            let typmod = Some(range << 16 | 0xFFFF);
            cases.extend(texts.iter().map(|text| {
                let read = eval::input(&s, 1186, typmod, text);
                let text = quoted(text);
                (
                    format!("{text}::interval {fields}"),
                    printed(&s, 1186, read),
                )
            }));
        }
        compared += cases.iter().filter(|(_, o)| *o != Outcome::Unknown).count();
        unknown += cases.iter().filter(|(_, o)| *o == Outcome::Unknown).count();
        failures.extend(
            compare(&cases, &mut client)
                .into_iter()
                .map(|f| format!("{f}\n  under {s:?}")),
        );
    }
    eprintln!("{compared} literals compared, {unknown} left unknown");
    assert!(
        failures.is_empty(),
        "{} of {compared} differ:\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n")
    );
}

/// Servers whose configuration, or whose clients, set what no migration
/// declares: no column that is NULL on one of them is NOT NULL — not by a
/// constant of the query, nor by one the migrations stored, read in the
/// server's own settings.
#[test]
fn eval_oracle_no_column_is_not_null_by_an_undeclared_setting() {
    const SERVERS: &[&str] = &[
        "SET TimeZone = 'UTC'",
        "SET TimeZone = 'America/Sao_Paulo'",
        "SET TimeZone = 'Asia/Kolkata'",
        "SET DateStyle = 'SQL, DMY'",
        "SET IntervalStyle = 'iso_8601'",
        "SET extra_float_digits = -3",
        "SET bytea_output = 'escape'",
    ];
    const SCHEMA: &str = "
        CREATE TABLE stored (
            at timestamptz CHECK (at > '2024-01-01 00:00'),
            ends timestamptz,
            n int,
            CHECK (ends > '2024-01-01 00:00' OR n IS NOT NULL)
        );
        CREATE TABLE days (day date CHECK (day > '2/3/2024'));
        CREATE TABLE defaulted (id int, at timestamptz DEFAULT '2024-01-01 00:00');
        CREATE TABLE parted (at timestamptz) PARTITION BY RANGE (at);
        CREATE TABLE parted_2024 PARTITION OF parted
            FOR VALUES FROM ('2024-01-01 00:00') TO ('2025-01-01 00:00');
        CREATE TABLE printed (i interval, f float8, b bytea, at timestamptz, day date);
        CREATE VIEW a_interval AS SELECT i FROM printed
            WHERE coalesce(i, interval '1 day')::text <> '1 day';
        CREATE VIEW a_float AS SELECT f FROM printed
            WHERE coalesce(f, 1.0::float8 / 3)::text <> '0.3333333333333333';
        CREATE VIEW a_bytea AS SELECT b FROM printed
            WHERE coalesce(b, '\\x61'::bytea)::text <> '\\x61';
        CREATE VIEW a_day AS SELECT at FROM printed
            WHERE coalesce(at, '2024-01-01 00:00+00')::date <> '2024-01-01';
        CREATE VIEW a_zoneless AS SELECT at FROM printed
            WHERE coalesce(at, '2024-01-01 00:00') <> '2024-01-01 00:00+00';
        CREATE VIEW a_date AS SELECT day FROM printed
            WHERE coalesce(day, '2024-02-20')::text <> '2024-02-20';
        CREATE VIEW a_case AS
            SELECT CASE WHEN interval '1 day'::text = '1 day' THEN 1 END AS x;
        CREATE MATERIALIZED VIEW kept_float AS
            SELECT CASE WHEN (1.0::float8 / 3)::text = '0.3333333333333333' THEN 1 END AS x;
        CREATE VIEW having_float AS SELECT max(f) AS m FROM printed
            HAVING coalesce(max(f), 1.0::float8 / 3)::text <> '0.3333333333333333';
        CREATE VIEW having_interval AS SELECT max(i) AS m FROM printed
            HAVING coalesce(max(i), interval '1 day')::text <> '1 day';
        CREATE VIEW having_bytea AS SELECT max(b) AS m FROM printed
            HAVING coalesce(max(b), '\\x61'::bytea)::text <> '\\x61';
        CREATE VIEW or_float AS SELECT f FROM printed
            WHERE f IS NOT NULL OR (1.0::float8 / 3)::text <> '0.3333333333333333';
        CREATE VIEW or_bytea AS SELECT b FROM printed
            WHERE b IS NOT NULL OR ('\\x61'::bytea)::text <> '\\x61';
        CREATE VIEW case_float AS SELECT f FROM printed
            WHERE CASE WHEN (1.0::float8 / 3)::text = '0.3333333333333333'
                THEN f IS NOT NULL ELSE true END;
        CREATE VIEW case_bytea AS SELECT b FROM printed
            WHERE CASE WHEN ('\\x61'::bytea)::text = '\\x61' THEN b IS NOT NULL ELSE true END;
        CREATE VIEW selected_float AS
            SELECT CASE WHEN (1.0::float8 / 3)::text = '0.3333333333333333' THEN 1 END AS x;
        CREATE VIEW selected_bytea AS
            SELECT CASE WHEN ('\\x61'::bytea)::text = '\\x61' THEN 1 END AS x;
        CREATE VIEW coalesced_bytea AS
            SELECT coalesce(CASE WHEN ('\\x61'::bytea)::text <> '\\x61' THEN NULL::int ELSE 1 END,
                NULL) AS x;
        CREATE MATERIALIZED VIEW kept AS SELECT i FROM printed
            WHERE coalesce(i, interval '1 day')::text <> '1 day';";
    // Rows, each stored where the server's constraints allow it, and queries.
    const ROWS: &[&str] = &[
        "INSERT INTO stored (at) VALUES ('2023-12-31 20:00+00')",
        "INSERT INTO stored (ends) VALUES ('2023-12-31 20:00+00')",
        "INSERT INTO days VALUES ('2024-02-20')",
        "INSERT INTO defaulted (id) VALUES (1)",
        "INSERT INTO parted VALUES ('2023-12-31 20:00+00')",
        "INSERT INTO printed DEFAULT VALUES",
    ];
    const QUERIES: &[&str] = &[
        "SELECT CASE WHEN '2024-01-01 00:00'::timestamptz = '2024-01-01 00:00+00' THEN 1 END",
        "SELECT CASE WHEN '2/3/2024'::date = '2024-02-03' THEN 1 END",
        "SELECT CASE WHEN at > '2024-01-01 00:00+00' THEN 1 END FROM stored WHERE at IS NOT NULL",
        "SELECT n FROM stored WHERE ends < '2024-01-01 00:00+00'",
        "SELECT CASE WHEN day > '2024-03-01' THEN 1 END FROM days WHERE day IS NOT NULL",
        "SELECT CASE WHEN at = '2024-01-01 00:00+00' THEN 1 END FROM defaulted",
        "INSERT INTO defaulted (id) VALUES (2) \
         RETURNING CASE WHEN at = '2024-01-01 00:00+00' THEN 1 END",
        "SELECT CASE WHEN at >= '2024-01-01 00:00+00' THEN 1 END FROM parted_2024",
        "SELECT i FROM printed WHERE coalesce(i, interval '1 day')::text <> '1 day'",
        "SELECT f FROM printed WHERE coalesce(f, 1.0::float8 / 3)::text <> '0.3333333333333333'",
        "SELECT i FROM a_interval",
        "SELECT s.i FROM (SELECT * FROM a_interval) s JOIN printed p ON true",
        "SELECT f FROM a_float",
        "SELECT b FROM a_bytea",
        "SELECT at FROM a_day",
        "SELECT at FROM a_zoneless",
        "SELECT day FROM a_date",
        "SELECT x FROM a_case",
        "SELECT i FROM kept",
        "SELECT * FROM kept_float",
        "SELECT * FROM having_float",
        "SELECT * FROM having_interval",
        "SELECT * FROM having_bytea",
        "SELECT * FROM or_float",
        "SELECT * FROM or_bytea",
        "SELECT * FROM case_float",
        "SELECT * FROM case_bytea",
        "SELECT * FROM selected_float",
        "SELECT * FROM selected_bytea",
        "SELECT * FROM coalesced_bytea",
        r"SELECT b FROM printed WHERE coalesce(b, '\x61'::bytea)::text <> '\x61'",
    ];
    // What a migration sets is its own session's: who reads its views has the
    // server's settings.
    const OWN: &str =
        "SET TimeZone = 'UTC'; SET DateStyle = 'ISO, MDY'; SET IntervalStyle = 'postgres';";
    let mut null_somewhere = vec![false; QUERIES.len()];
    for own in ["", OWN] {
        let mut db = PgCatalog::new().unwrap();
        // (The server here isn't the one of the others.)
        db.skip_pg_sanity();
        db.apply_sql(&format!("{own} {SCHEMA}")).unwrap();
        for server in SERVERS {
            let mut client = connect();
            client
                .batch_execute(&format!(
                    "CREATE SCHEMA undeclared; SET search_path = undeclared;
                     {server}; {own} {SCHEMA}; {server}"
                ))
                .expect("the migrations");
            for row in ROWS {
                // (A CHECK of this server may refuse it.)
                let _ = client.batch_execute(row);
            }
            client
                .batch_execute(
                    "REFRESH MATERIALIZED VIEW kept; REFRESH MATERIALIZED VIEW kept_float",
                )
                .expect("refreshed");
            for (query, null) in QUERIES.iter().zip(&mut null_somewhere) {
                let messages = client.simple_query(query).expect(query);
                if messages.iter().any(
                    |m| matches!(m, postgres::SimpleQueryMessage::Row(r) if r.get(0).is_none()),
                ) {
                    *null = true;
                    assert!(
                        db.analyze(query).unwrap().columns[0].nullable,
                        "{query}: NULL after {server}, the migrations after {own:?}"
                    );
                }
            }
            client
                .batch_execute("DROP SCHEMA undeclared CASCADE")
                .expect("dropped");
        }
    }
    for (query, null) in QUERIES.iter().zip(null_somewhere) {
        assert!(null, "{query}: NULL on no server");
    }
}
