//! Running PostgreSQL's functions over constants.

use typedpg_pg_query::eval::{Outcome, call, input, output};

const BOOL: u32 = 16;
const INT4: u32 = 23;
const TEXT: u32 = 25;
const DATE: u32 = 1082;
const NUMERIC: u32 = 1700;

fn value(s: &str) -> Outcome {
    Outcome::Value(s.into())
}

fn error(outcome: Outcome) -> (String, String) {
    match outcome {
        Outcome::Error(e) => (e.sqlstate, e.message),
        other => panic!("{other:?}"),
    }
}

fn state(s: &str, m: &str) -> (String, String) {
    (s.into(), m.into())
}

#[test]
fn functions_compute_as_a_server_does() {
    // int4pl, numeric_div, textcat, date_pl_interval's cousin date_pli.
    assert_eq!(
        call(177, INT4, &[(INT4, Some("2")), (INT4, Some("3"))]),
        value("5")
    );
    assert_eq!(
        call(1727, NUMERIC, &[(NUMERIC, Some("1")), (NUMERIC, Some("3"))]),
        value("0.33333333333333333333")
    );
    assert_eq!(
        call(1258, TEXT, &[(TEXT, Some("a")), (TEXT, Some("é"))]),
        value("aé")
    );
    assert_eq!(
        call(1141, DATE, &[(DATE, Some("2024-02-28")), (INT4, Some("2"))]),
        value("2024-03-01")
    );
    assert_eq!(input(NUMERIC, None, " 1e3 "), value("1000"));
    assert_eq!(input(BOOL, None, "yes"), value("t"));
    assert_eq!(output(BOOL, "true"), value("t"));
}

#[test]
fn errors_are_the_servers() {
    assert_eq!(
        error(call(
            177,
            INT4,
            &[(INT4, Some("2147483647")), (INT4, Some("1"))]
        )),
        state("22003", "integer out of range")
    );
    assert_eq!(
        error(call(154, INT4, &[(INT4, Some("1")), (INT4, Some("0"))])),
        state("22012", "division by zero")
    );
    assert_eq!(
        error(input(INT4, None, "abc")),
        state("22P02", "invalid input syntax for type integer: \"abc\"")
    );
    // The state an error leaves behind doesn't reach the next call.
    assert_eq!(input(INT4, None, "7"), value("7"));
}

#[test]
fn what_is_not_certain_is_unknown() {
    // A function whose source isn't carried (pg_backend_pid), an OID that is
    // no function, the clock ('now').
    assert_eq!(call(2026, INT4, &[]), Outcome::Unknown);
    assert_eq!(call(4_000_000, INT4, &[]), Outcome::Unknown);
    assert_eq!(input(DATE, None, "today"), Outcome::Unknown);
    // Memory: repeat('x', 1000000000). Steps: factorial(32000).
    assert_eq!(
        call(1622, TEXT, &[(TEXT, Some("x")), (INT4, Some("1000000000"))]),
        Outcome::Unknown
    );
    let start = std::time::Instant::now();
    call(1376, NUMERIC, &[(20, Some("32177"))]);
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
}

#[test]
fn a_budget_exceeded_leaves_the_parser_working() {
    for _ in 0..50 {
        call(
            1622,
            TEXT,
            &[(TEXT, Some("xyz")), (INT4, Some("900000000"))],
        );
        assert!(typedpg_pg_query::parse("SELECT 1").is_ok());
    }
}
