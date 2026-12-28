//! Differential test of the functions the evaluator runs
//! (`src/eval/allowed.txt`): each one, over edge values and random ones
//! (fixed seed), gives what the same call gives on a real PostgreSQL —
//! text, NULL, or SQLSTATE and message. A listed function no case gets a
//! value from fails the test: a function enters the list proven.
//!
//! `scripts/run-pg-sanity.sh eval_oracle` runs it.
#![cfg(feature = "pg_sanity")]

use std::collections::BTreeMap;

use postgres::{Client, NoTls};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};
use typedpg_analyzer::PgCatalog;
use typedpg_pg_query::eval::{self, Outcome};

const SEED: u64 = 0x7065_6470;

/// Calls a function of several arguments gets, beyond its edge values alone.
const CALLS: usize = 160;

/// Arguments the generator is unlikely to come up with together.
const EXTRA: &[(&str, &[&str])] = &[
    ("extract_date", &["year", "2024-02-29"]),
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
];

/// Edge values of each type.
fn edges(t: &str) -> &'static [&'static str] {
    match t {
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
        "date" => format!(
            "{:04}-{:02}-{:02}",
            rng.random_range(1..9999),
            rng.random_range(1..13),
            rng.random_range(1..29)
        ),
        other => panic!("no values of type {other}"),
    }
}

/// A listed function.
struct Function {
    oid: u32,
    prosrc: String,
    args: Vec<String>,
    ret: String,
}

fn listed() -> Vec<Function> {
    include_str!("../src/eval/allowed.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let words: Vec<&str> = l.split(' ').collect();
            let [oid, signature, ret, _] = words[..] else {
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
            }
        })
        .collect()
}

type Args = Vec<Option<String>>;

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
            calls.extend(edges(t).iter().map(|v| vec![Some((*v).to_owned())]));
            calls.extend((0..CALLS / 4).map(|_| vec![Some(random(t, rng))]));
        }
        args => calls.extend((0..CALLS).map(|_| {
            args.iter()
                .map(|t| {
                    Some(if rng.random_bool(0.7) {
                        (*edges(t).choose(rng).unwrap()).to_owned()
                    } else {
                        random(t, rng)
                    })
                })
                .collect()
        })),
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
    let types: BTreeMap<&str, u32> = catalog
        .pg_type()
        .values()
        .filter(|t| t.typnamespace.get() == 11)
        .map(|t| (t.typname.as_str(), t.oid.get()))
        .collect();
    let mut failures = Vec::new();
    let (mut compared, mut unknown) = (0, 0);
    for f in listed() {
        // Its own seed: adding a function doesn't change another's cases.
        let mut rng = StdRng::seed_from_u64(SEED ^ u64::from(f.oid));
        let row = catalog
            .pg_proc()
            .values()
            .find(|p| p.oid.get() == f.oid)
            .expect("a function of the catalog");
        let cases: Vec<(String, Outcome)> = calls(&f, row.proisstrict, &mut rng)
            .into_iter()
            .map(|call| {
                let args: Vec<(u32, Option<&str>)> = f
                    .args
                    .iter()
                    .zip(&call)
                    .map(|(t, v)| (types[t.as_str()], v.as_deref()))
                    .collect();
                let written: Vec<String> = f
                    .args
                    .iter()
                    .zip(&call)
                    .map(|(t, v)| constant(t, v.as_deref()))
                    .collect();
                (
                    format!("pg_catalog.\"{}\"({})", row.proname, written.join(", ")),
                    eval::call(f.oid, types[f.ret.as_str()], &args),
                )
            })
            .collect();
        compared += cases.iter().filter(|(_, o)| *o != Outcome::Unknown).count();
        unknown += cases.iter().filter(|(_, o)| *o == Outcome::Unknown).count();
        if !cases.iter().any(|(_, o)| matches!(o, Outcome::Value(_))) {
            failures.push(format!(
                "{} ({}): no case gives a value; add one to EXTRA, or drop it from the list",
                f.prosrc, f.oid
            ));
        }
        failures.extend(compare(&cases, &mut client));
    }
    eprintln!("{compared} calls compared, {unknown} left unknown");
    assert!(
        failures.is_empty(),
        "{} of {compared} calls differ:\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n")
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
    let catalog = PgCatalog::new().unwrap();
    let mut client = connect();
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut texts: Vec<String> = TEXTS.iter().map(|t| (*t).to_owned()).collect();
    texts.extend((0..400).map(|_| {
        (0..rng.random_range(1..7))
            .map(|_| *b"0123456789+-._eExbo aNfty".choose(&mut rng).unwrap() as char)
            .collect()
    }));
    let mut failures = Vec::new();
    for t in [
        "bool", "int2", "int4", "int8", "numeric", "text", "varchar", "bpchar", "char",
    ] {
        let oid = catalog
            .pg_type()
            .values()
            .find(|ty| ty.typname == t && ty.typnamespace.get() == 11)
            .unwrap()
            .oid
            .get();
        let cases: Vec<(String, Outcome)> = texts
            .iter()
            .map(|text| (constant(t, Some(text)), eval::input(oid, None, text)))
            .collect();
        failures.extend(compare(&cases, &mut client));
    }
    // Only what every DateStyle reads the same is read (`eval::allowed`).
    let dates: Vec<(String, Outcome)> = texts
        .iter()
        .filter(|t| t.len() == 10 && t.as_bytes()[4] == b'-' && t.as_bytes()[7] == b'-')
        .map(|t| (constant("date", Some(t)), eval::input(1082, None, t)))
        .collect();
    assert!(dates.len() >= 4);
    failures.extend(compare(&dates, &mut client));
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n")
    );
}
