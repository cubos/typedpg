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

fn parts(items: &[Option<&str>]) -> Vec<Option<String>> {
    items.iter().map(|i| i.map(str::to_owned)).collect()
}

#[test]
fn a_container_literal_is_split_into_its_parts() {
    let array = eval::array_parts(b',', r#"[2:3]={{a b,"c,d"},{NULL,"NULL"}}"#);
    assert!(array.is_some_and(|a| a.error.is_some()));
    let array = eval::array_parts(b',', r#"{{a b,"c,d"},{NULL,"NULL"}}"#).unwrap();
    assert_eq!(
        array.items,
        parts(&[Some("a b"), Some("c,d"), None, Some("NULL")])
    );
    assert_eq!(array.dimensions(), [(1, 2), (1, 2)]);
    assert_eq!(array.error, None);
    let box_like = eval::array_parts(b';', "[0:1]={(1,2),(3,4);x}").unwrap();
    assert_eq!(box_like.items, parts(&[Some("(1,2),(3,4)"), Some("x")]));
    assert_eq!(box_like.dimensions(), [(0, 2)]);
    // What was read before the error is there.
    let broken = eval::array_parts(b',', "{1,x").unwrap();
    assert_eq!(broken.items, parts(&[Some("1")]));
    assert_eq!(
        broken.error.unwrap().message,
        "malformed array literal: \"{1,x\""
    );

    let range = eval::range_parts("[a,\"b c\")").unwrap();
    assert_eq!(range.items, parts(&[Some("a"), Some("b c")]));
    assert_eq!(range.inclusive(), (true, false));
    assert!(!range.is_empty_range());
    assert_eq!(
        eval::range_parts("(,5]").unwrap().items,
        parts(&[None, Some("5")])
    );
    assert!(eval::range_parts(" empty ").unwrap().is_empty_range());
    assert_eq!(
        eval::multirange_parts("{[a,b), empty, (c,d]}")
            .unwrap()
            .items,
        parts(&[Some("[a,b)"), Some("(c,d]")])
    );

    let record = eval::record_parts(3, r#"(1,,"x ""y""")"#).unwrap();
    assert_eq!(record.items, parts(&[Some("1"), None, Some("x \"y\"")]));
    assert_eq!(record.error, None);
    let short = eval::record_parts(3, "(1,2)").unwrap();
    assert_eq!(short.items, parts(&[Some("1"), Some("2")]));
    assert_eq!(
        short.error.unwrap().detail.as_deref(),
        Some("Too few columns.")
    );
}

#[test]
fn literals_of_the_other_types() {
    for (ty, text, printed) in [
        (701, "0.1e1", "1"),
        (701, "1e300", "1e+300"),
        (700, "0.1", "0.1"),
        (
            2950,
            "{A0EEBC99-9C0B4EF8-BB6D6BB9-BD380A11}",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
        ),
        (
            3802,
            r#"{"b": 1.0, "a": [null, "x"]}"#,
            r#"{"a": [null, "x"], "b": 1.0}"#,
        ),
        (114, "[1, 2]", "[1, 2]"),
        (4072, "$.a[*] ? (@ > 1)", "$.\"a\"[*]?(@ > 1)"),
        (
            4072,
            "$ ? (@ like_regex \"^a\" flag \"i\")",
            "$?(@ like_regex \"^a\" flag \"i\")",
        ),
        (869, "10.0.0.1/8", "10.0.0.1/8"),
        (650, "10.1", "10.1.0.0/16"),
        (829, "08002b010203", "08:00:2b:01:02:03"),
        (1560, "xF", "1111"),
        (600, " ( 1 , 2.50 ) ", "(1,2.5)"),
        (603, "(1,2),(3,4)", "(3,4),(1,2)"),
        (1007, "{1,NULL, 3}", "{1,NULL,3}"),
        (1015, "{a,\"b c\"}", "{a,\"b c\"}"),
        (1182, "{2024-1-2}", "{2024-01-02}"),
        (3904, "[1,5]", "[1,6)"),
        (3906, "(1.0,2.50]", "(1.0,2.50]"),
        (3912, "(2024-01-01,)", "[2024-01-02,)"),
        (4451, "{[1,2),[2,4)}", "{[1,4)}"),
        (3614, "b:2 a 'c d':1A", "'a' 'b':2 'c d':1A"),
        (3615, "a & !b | 'c d':*", "'a' & !'b' | 'c d':*"),
        (17, "a\\001", "\\x6101"),
        (3220, "16/B374D848", "16/B374D848"),
        (27, "(0,1)", "(0,1)"),
        (30, "1 2 3", "1 2 3"),
        (1033, "=r/x", "?"),
        (790, "$1,234.50", "?"),
        (5038, "10:20:10,14", "10:20:10,14"),
    ] {
        let expected = match printed {
            "?" => Outcome::Unknown,
            _ => value(printed),
        };
        assert_eq!(input(ty, None, text), expected, "{ty} {text}");
    }
    for (ty, text, sqlstate, message) in [
        (
            701,
            "1e999",
            "22003",
            "\"1e999\" is out of range for type double precision",
        ),
        (
            2950,
            "x",
            "22P02",
            "invalid input syntax for type uuid: \"x\"",
        ),
        (114, "{", "22P02", "invalid input syntax for type json"),
        (
            4072,
            "$ ? (@ like_regex \"(\")",
            "2201B",
            "invalid regular expression: parentheses () not balanced",
        ),
        (
            869,
            "1.2.3",
            "22P02",
            "invalid input syntax for type inet: \"1.2.3\"",
        ),
        (
            650,
            "10.0.0.1/8",
            "22P02",
            "invalid cidr value: \"10.0.0.1/8\"",
        ),
        (1560, "102", "22P02", "\"2\" is not a valid binary digit"),
        (
            600,
            "(1)",
            "22P02",
            "invalid input syntax for type point: \"(1)\"",
        ),
        (
            1007,
            "{1,x}",
            "22P02",
            "invalid input syntax for type integer: \"x\"",
        ),
        (
            3904,
            "[2,1]",
            "22000",
            "range lower bound must be less than or equal to range upper bound",
        ),
        (3614, "'a", "42601", "syntax error in tsvector: \"'a\""),
        (
            790,
            "abc",
            "22P02",
            "invalid input syntax for type money: \"abc\"",
        ),
        (1033, "x", "22P02", "unrecognized key word: \"x\""),
    ] {
        assert_eq!(
            error(input(ty, None, text)),
            state(sqlstate, message),
            "{ty}"
        );
    }
    let digits = |float_digits| Session {
        float_digits,
        ..Session::default()
    };
    assert_eq!(eval::output(&digits(0), 701, "0.1"), value("0.1"));
    assert_eq!(eval::output(&digits(3), 701, "0.1"), value("0.1"));
    assert_eq!(
        eval::output(&digits(-5), 701, "1.23456789012"),
        value("1.23456789")
    );
    assert_eq!(eval::regex_error("a(", 3).unwrap().sqlstate, "2201B");
    assert_eq!(eval::regex_error("a+", 3), None);
}
