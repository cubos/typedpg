//! Running PostgreSQL's functions over constants.

use typedpg_pg_query::eval::{self, DateOrder, DateStyle, IntervalStyle, Outcome, Session};

const BOOL: u32 = 16;
const INT4: u32 = 23;
const TEXT: u32 = 25;
const DATE: u32 = 1082;
const TIMESTAMP: u32 = 1114;
const TIMESTAMPTZ: u32 = 1184;
const INTERVAL: u32 = 1186;
const TIMETZ: u32 = 1266;
const NUMERIC: u32 = 1700;

fn call(func: u32, ret: u32, args: &[(u32, Option<&str>)]) -> Outcome {
    eval::call(&Session::default(), func, ret, args)
}

fn input(ty: u32, typmod: Option<i32>, text: &str) -> Outcome {
    eval::input(&Session::default(), ty, typmod, text)
}

fn output(ty: u32, value: &str) -> Outcome {
    eval::output(&Session::default(), ty, value)
}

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
    // An error whatever the clock says.
    assert_eq!(
        error(input(DATE, None, "today 25:00")),
        state(
            "22008",
            "date/time field value out of range: \"today 25:00\""
        )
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

fn in_zone(timezone: Option<&str>) -> Session {
    Session {
        timezone: timezone.map(str::to_owned),
        ..Session::default()
    }
}

#[test]
fn dates_and_times_are_read_under_the_sessions_settings() {
    assert_eq!(input(DATE, None, "2/3/2024"), value("2024-02-03"));
    let dmy = Session {
        date_order: DateOrder::Dmy,
        date_style: DateStyle::German,
        ..Session::default()
    };
    assert_eq!(
        eval::input(&dmy, DATE, None, "2/3/2024"),
        value("2024-03-02")
    );
    assert_eq!(eval::output(&dmy, DATE, "2024-03-02"), value("02.03.2024"));

    assert_eq!(input(INTERVAL, None, "1 day ago"), value("P-1D"));
    assert_eq!(output(INTERVAL, "P-1D"), value("-1 days"));
    let sql = Session {
        interval_style: IntervalStyle::SqlStandard,
        ..Session::default()
    };
    assert_eq!(input(INTERVAL, None, "-1 1:00"), value("P-1DT1H"));
    assert_eq!(
        eval::input(&sql, INTERVAL, None, "-1 1:00"),
        value("P-1DT-1H")
    );
    assert_eq!(
        eval::output(&sql, INTERVAL, "P-1DT-1H"),
        value("-1 1:00:00")
    );

    let noon = "2024-01-01 12:00";
    // The session's offset, whatever the day.
    assert_eq!(
        eval::input(&in_zone(Some("5.5")), TIMETZ, None, "12:00"),
        value("12:00:00+05:30")
    );
    assert_eq!(input(TIMETZ, None, "now"), Outcome::Unknown);
    for (zone, utc) in [
        (Some("UTC"), "2024-01-01 12:00:00+00"),
        (Some("Etc/GMT+3"), "2024-01-01 15:00:00+00"),
        (Some("-3"), "2024-01-01 15:00:00+00"),
        (Some("5.5"), "2024-01-01 06:30:00+00"),
        (Some("INTERVAL '-3:00'"), "2024-01-01 15:00:00+00"),
        (Some("<+0530>-5:30"), "2024-01-01 06:30:00+00"),
    ] {
        let read = eval::input(&in_zone(zone), TIMESTAMPTZ, None, noon);
        assert_eq!(read, value(utc), "{zone:?}");
    }
}

#[test]
fn a_zone_with_a_history_is_not_known() {
    for zone in [
        None,
        Some("America/Sao_Paulo"),
        Some("US/Eastern"),
        Some("EST5EDT"),
        Some("posix/UTC"),
        Some("no such zone"),
    ] {
        let session = in_zone(zone);
        let read = |t, text| eval::input(&session, t, None, text);
        assert_eq!(read(TIMESTAMPTZ, "2024-01-01 12:00"), Outcome::Unknown);
        assert_eq!(read(TIMETZ, "12:00"), Outcome::Unknown);
        // What doesn't depend on it is.
        assert_eq!(
            read(TIMESTAMPTZ, "2024-01-01T12:00Z"),
            value("2024-01-01 12:00:00+00")
        );
        assert_eq!(
            read(TIMESTAMPTZ, "2024-01-01 12:00-03"),
            value("2024-01-01 15:00:00+00")
        );
        assert_eq!(read(DATE, "2024-01-01"), value("2024-01-01"));
        assert_eq!(
            read(TIMESTAMP, "2024-01-01 1:00 pm"),
            value("2024-01-01 13:00:00")
        );
        assert_eq!(
            error(read(DATE, "not a date")),
            state(
                "22007",
                "invalid input syntax for type date: \"not a date\""
            )
        );
        // EST may be another offset there.
        assert_eq!(read(TIMESTAMPTZ, "2024-01-01 12:00 EST"), Outcome::Unknown);
        assert_eq!(read(INT4, "7"), value("7"));
    }
}

#[test]
fn a_zone_a_literal_names_is_read_when_its_offset_is_known() {
    let read = |text| input(TIMESTAMPTZ, None, text);
    assert_eq!(
        read("2024-01-01 12:00 EST"),
        value("2024-01-01 17:00:00+00")
    );
    assert_eq!(
        read("2024-01-01 12:00 Etc/GMT-2"),
        value("2024-01-01 10:00:00+00")
    );
    assert_eq!(read("2024-01-01 12:00 America/Sao_Paulo"), Outcome::Unknown);
    assert_eq!(read("2024-01-01 12:00 msk"), Outcome::Unknown);
    assert_eq!(
        input(TIMESTAMP, None, "2024-01-01 12:00 America/Sao_Paulo"),
        value("2024-01-01 12:00:00")
    );
    assert_eq!(
        error(read("2024-01-01 12:00 America/Atlantis")),
        state("22023", "time zone \"america/atlantis\" not recognized")
    );
    assert_eq!(error(read("2024-13-01 12:00 America/Sao_Paulo")).0, "22008");
}

#[test]
fn the_numbers_of_a_date_or_time() {
    assert_eq!(eval::internal(DATE, "2000-01-02"), Some(vec![1]));
    assert_eq!(
        eval::internal(DATE, "-infinity"),
        Some(vec![i64::from(i32::MIN)])
    );
    assert_eq!(
        eval::internal(TIMESTAMPTZ, "2000-01-01 00:00:01+00"),
        Some(vec![1_000_000])
    );
    assert_eq!(
        eval::internal(INTERVAL, "P1Y-2DT0.5S"),
        Some(vec![12, -2, 500_000])
    );
    assert_eq!(eval::internal(INT4, "1"), None);
}
