//! What the evaluator answers for whole expressions. Under `pg_sanity`
//! every known answer is compared with a real server's (the functions
//! themselves are by `tests/eval_oracle.rs`).

use typedpg_pg_query::ast;

use super::*;
use crate::scope::Scope;

fn expression(sql: &str) -> ast::Node {
    let parsed = typedpg_pg_query::parse(&format!("SELECT {sql}")).unwrap();
    let Some(ast::Node::SelectStmt(s)) = parsed.tree.stmts[0].stmt.clone() else {
        panic!("{sql}");
    };
    match s.target_list.first().cloned() {
        Some(Some(ast::Node::ResTarget(t))) => t.val.clone().unwrap(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn shown(outcome: Outcome) -> String {
    match outcome {
        Outcome::Value(_, v) => v,
        Outcome::Null => "NULL".to_owned(),
        Outcome::Unknown => "unknown".to_owned(),
        Outcome::Error(e) => format!("{}: {}", e.sqlstate, e.message()),
    }
}

fn evaluated(db: &PgCatalog, sql: &str) -> String {
    shown(constant(Some(&expression(sql)), db))
}

/// `constants` evaluate to these on a server too.
#[cfg(feature = "pg_sanity")]
fn check_on_server(constants: &[(&str, &str)]) {
    let url = std::env::var("POSTGRES_URL").expect("POSTGRES_URL (scripts/run-pg-sanity.sh)");
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    client
        .batch_execute("SET IntervalStyle = iso_8601; SET TimeZone = 'UTC'")
        .unwrap();
    for (sql, expected) in constants {
        let on_server =
            match client.query_one(&format!("SELECT format('%s', {sql}), ({sql}) IS NULL"), &[]) {
                Ok(row) if row.get(1) => "NULL".to_owned(),
                Ok(row) => row.get(0),
                Err(e) => {
                    let e = e.as_db_error().expect("an error of the server");
                    // As `Failure::new` joins them.
                    let detail = e.detail().map(|d| {
                        let d = d.trim_end_matches('.');
                        format!(": {}{}", d[..1].to_lowercase(), &d[1..])
                    });
                    format!(
                        "{}: {}{}",
                        e.code().code(),
                        e.message(),
                        detail.unwrap_or_default()
                    )
                }
            };
        assert_eq!(on_server, *expected, "PostgreSQL: {sql}");
    }
}

fn check(constants: &[(&str, &str)]) {
    let db = PgCatalog::new().unwrap();
    let wrong: Vec<String> = constants
        .iter()
        .map(|(sql, expected)| (sql, expected, evaluated(&db, sql)))
        .filter(|(_, expected, got)| *expected != got)
        .map(|(sql, expected, got)| format!("{sql}: {got}, not {expected}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    #[cfg(feature = "pg_sanity")]
    check_on_server(constants);
}

#[test]
fn constants_give_what_postgresql_gives() {
    check(&[
        // Integers: each operand's own type, division towards zero.
        ("2 + 3 * 4", "14"),
        (r#"'abc'::"char""#, "a"),
        ("-7 / 2", "-3"),
        ("-7 % 2", "-1"),
        ("2147483647::int8 + 1", "2147483648"),
        ("abs(-5)", "5"),
        ("upper('ção i' COLLATE \"C\")", "çãO I"),
        ("lower('ABC')", "abc"),
        ("gcd(12, 18)", "6"),
        ("5 # 3", "6"),
        ("1 << 40", "256"),
        ("point '(1,5)' <-> point '(1,2)'", "3"),
        ("circle '<(1,0),1>' * point '(2,0)'", "<(2,0),2>"),
        // Arrays: their bounds, parts, and comparisons.
        ("array_length(ARRAY[1, 2, 3], 1)", "3"),
        ("array_length(ARRAY[1, 2, 3], 2)", "NULL"),
        ("array_length('{}'::int[], 1)", "NULL"),
        ("array_lower('[2:4]={1,2,3}'::int[], 1)", "2"),
        ("array_upper('[2:4]={1,2,3}'::int[], 1)", "4"),
        ("array_ndims(ARRAY[ARRAY[1, 2], ARRAY[3, 4]])", "2"),
        ("cardinality(ARRAY[ARRAY[1, 2], ARRAY[3, 4]])", "4"),
        ("cardinality('{}'::text[])", "0"),
        ("(ARRAY[1, 2, 3])[2]", "2"),
        ("(ARRAY[1, 2, 3])[4]", "NULL"),
        ("(ARRAY[1, 2, 3])[2:]", "{2,3}"),
        ("('[0:2]={5,6,7}'::int[])[:1]", "{5,6}"),
        ("('{{1,2},{3,4}}'::int[])[2:2]", "{{3,4}}"),
        ("('{{1,2},{3,4}}'::int[])[2][1]", "3"),
        ("ARRAY[1, 2] || 3", "{1,2,3}"),
        ("0 || ARRAY[1, NULL]", "{0,1,NULL}"),
        ("ARRAY[1, 2] || ARRAY[ARRAY[3, 4]]", "{{1,2},{3,4}}"),
        (
            "ARRAY['a b', NULL, 'c'] || ARRAY['']",
            r#"{"a b",NULL,c,""}"#,
        ),
        ("ARRAY[1, 2] = '{1,2}'", "t"),
        ("ARRAY[1, 2] = '[0:1]={1,2}'", "f"),
        ("ARRAY[1, NULL] <> ARRAY[1, 2]", "t"),
        ("ARRAY[1, 2] < ARRAY[1, 3]", "t"),
        ("ARRAY['a', 'B'] = ARRAY['a', 'b']", "f"),
        // jsonb: numbers by value, strings by their bytes.
        (
            r#"'{"a": 1.0, "b": "x"}'::jsonb = '{"b": "x", "a": 1}'"#,
            "t",
        ),
        (r#"'["x"]'::jsonb = '["y"]'"#, "f"),
        (r#"'{"a": [1, 2]}'::jsonb @> '{"a": [2]}'"#, "t"),
        (r#"'{"a": 1}'::jsonb ? 'b'"#, "f"),
        // numeric: PostgreSQL's scale.
        ("1.10 + 2.205", "3.305"),
        ("1.10 * 2.0", "2.200"),
        ("1::numeric / 3", "0.33333333333333333333"),
        ("round(2.5)", "3"),
        ("round(-2.5)", "-3"),
        ("trunc(2.9)", "2"),
        ("lpad('7', 3)", "  7"),
        ("1.255::numeric(3,2)", "1.26"),
        ("trunc(-1.999, 2)", "-1.99"),
        ("1e3 = 1000", "t"),
        ("sqrt(2::numeric)", "1.414213562373095"),
        ("7::int2", "7"),
        ("2.5::int4", "3"),
        // Text.
        ("'a' || 'b' || 1", "ab1"),
        ("true || 'x'", "truex"),
        ("quote_literal(1.50)", "'1.50'"),
        ("quote_nullable(NULL::int)", "NULL"),
        ("length('日本')", "2"),
        ("'abc'::varchar(2)", "ab"),
        ("'ab'::char(4) || 'c'", "abc"),
        ("substr('abcdef', 2, 3)", "bcd"),
        ("'abc' LIKE 'a%'", "t"),
        ("'b' COLLATE \"C\" > 'B' COLLATE \"C\"", "t"),
        // Booleans, NULLs, three-valued logic.
        ("NULL AND false", "f"),
        ("NULL OR true", "t"),
        ("NOT NULL::bool", "NULL"),
        ("1 + NULL", "NULL"),
        ("NULL::int IS NULL", "t"),
        ("1 IS DISTINCT FROM NULL", "t"),
        ("NULLIF(1, 1)", "NULL"),
        ("COALESCE(NULL, 2)", "2"),
        ("GREATEST(1, NULL, 3)", "3"),
        ("LEAST('b' COLLATE \"C\", 'a')", "a"),
        ("1 IN (2, NULL)", "NULL"),
        ("1 NOT IN (2, 3)", "t"),
        ("2 BETWEEN 1 AND 3", "t"),
        ("2 = ANY (ARRAY[1, 2])", "t"),
        ("2 = ANY ('{1,2}')", "t"),
        ("2 <> ALL ('{1,NULL}'::int[])", "NULL"),
        ("NULL::int = ANY ('{}')", "f"),
        ("2 = ANY (NULL::int[])", "NULL"),
        ("date '2024-01-02' = ANY ('{2024-01-02}')", "t"),
        ("num_nulls(1, NULL, 'a')", "1"),
        ("'yes'::bool", "t"),
        ("1::bool", "t"),
        // Dates and times, in the form every setting reads the same.
        ("'Jan 2 2024'::date", "2024-01-02"),
        (
            "'2024-01-31'::date + interval '1 month'",
            "2024-02-29 00:00:00",
        ),
        (
            "'2024-03-10 12:00'::timestamp - '2024-03-01'::timestamp",
            "P9DT12H",
        ),
        ("interval '1 day ago' < interval '0'", "t"),
        ("- interval '1 day ago'", "P1D"),
        ("interval '1 mon 2 days 03:00' * 2.0", "P2M4DT6H"),
        ("interval '1 day' * 1.5", "P1DT12H"),
        ("0.1 * interval '1 hour'", "PT6M"),
        ("interval '1 mon' / 4", "P7DT12H"),
        ("interval '3 days 01:00' / 3", "P1DT20M"),
        (
            "'2024-01-02 10:00+02'::timestamptz AT TIME ZONE 'UTC'",
            "2024-01-02 08:00:00",
        ),
        (
            "date_trunc('month', '2024-02-29 10:00'::timestamp)",
            "2024-02-01 00:00:00",
        ),
        (
            "extract(epoch FROM interval '1 day 1 second')",
            "86401.000000",
        ),
        ("'10:00'::time + interval '15 hours'", "01:00:00"),
        ("'1:30 pm'::time(0)", "13:30:00"),
        (
            "GREATEST('2024-01-02'::timestamp, '2023-01-02')",
            "2024-01-02 00:00:00",
        ),
        ("'2024-02-28'::date + 2", "2024-03-01"),
        ("'2024-03-01'::date - '2024-02-01'::date", "29"),
        ("make_date(2024, 2, 29)", "2024-02-29"),
        ("extract(year FROM '2024-03-01'::date)", "2024"),
        // A branch that isn't taken isn't run.
        ("CASE WHEN true THEN 1 ELSE 1 / 0 END", "1"),
        ("CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' END", "b"),
        ("COALESCE(1, 1 / 0)", "1"),
        ("true OR 1 / 0 = 1", "t"),
        // Errors, with their SQLSTATE.
        ("1 / 0", "22012: division by zero"),
        ("1 % 0", "22012: division by zero"),
        ("2147483647 + 1", "22003: integer out of range"),
        ("40000::int2", "22003: smallint out of range"),
        ("(-2147483648) / (-1)", "22003: integer out of range"),
        ("9223372036854775807 + 1", "22003: bigint out of range"),
        (
            "123.45::numeric(4,2)",
            "22003: numeric field overflow: a field with precision 4, scale 2 must round to an \
             absolute value less than 10^2",
        ),
        (
            "'NaN'::numeric::int",
            "0A000: cannot convert NaN to integer",
        ),
        (
            "'x'::text::int",
            "22P02: invalid input syntax for type integer: \"x\"",
        ),
        (
            "'40000'::text::int2",
            "22003: value \"40000\" is out of range for type smallint",
        ),
        (
            "sqrt(-1::numeric)",
            "2201F: cannot take square root of a negative number",
        ),
        (
            "make_date(2024, 2, 30)",
            "22008: date field value out of range: 2024-02-30",
        ),
        (
            "interval '178956970 years' + interval '1 year'",
            "22008: interval out of range",
        ),
        (
            "'294276-12-31'::timestamp + interval '1 year'",
            "22008: timestamp out of range",
        ),
        ("chr(0)", "54000: null character not permitted"),
        (
            "substr('abc', 1, -1)",
            "22011: negative substring length not allowed",
        ),
    ]);
}

/// Answers a server's settings, locale, clock or data may change, and
/// functions that aren't proven: nothing is said, and nothing refused.
#[test]
fn what_is_not_certain_is_unknown() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE FUNCTION twice(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 * 2';
         CREATE DOMAIN small AS int CHECK (VALUE < 10);",
    )
    .unwrap();
    for sql in [
        // The database's collation isn't known: it orders and maps case.
        "'b' > 'B'",
        "upper('i')",
        "'b' COLLATE \"en_US\" > 'B' COLLATE \"en_US\"",
        r#"'["b"]'::jsonb > '["B"]'"#,
        "ARRAY['b'] > ARRAY['B']",
        // Stable: an execution's to run, under its DateStyle.
        "'2024-01-02'::date::text",
        "'2024-01-02 10:00+00'::timestamptz::date",
        // The time zone database.
        "'2024-01-02 10:00 America/Sao_Paulo'::timestamptz",
        "'2024-01-02 10:00+00'::timestamptz AT TIME ZONE 'Europe/Paris'",
        // The clock, the session.
        "now() IS NULL",
        "CURRENT_DATE = CURRENT_DATE",
        "current_setting('x')",
        // libm: glibc and musl differ in a distance's last bit.
        "point '(41.079217568784998,16.67275081737445)' <-> point '(0,0)'",
        "circle '<(0,0),1>' * point '(3,4)'",
        // A server for arm64 fuses the sum of two rounded products.
        "interval '2772 days' * 2.971613572",
        "2.971613572 * interval '2772 days'",
        "interval '1 day 1 hour' * 1.5",
        "interval '1 day 1 hour' / 3",
        "ln(2.0)",
        "2.0 ^ 3.0",
        "exp(2.0::float8)",
        "2 ^ 0.5::float8",
        // Functions and types that aren't listed.
        "twice(2)",
        "md5('a')",
        // lc_monetary: a yen has no cents, and reads the first; a euro groups
        // by dots; what isn't a digit may be a currency.
        "'92233720368547758.08'::money",
        "'1.2.3'::money",
        "'12 EUR'::money",
        // A domain's CHECK may refuse the value.
        "50::small",
        // A budget.
        "repeat('ab', 500000000)",
        // What reads rows.
        "(SELECT 1)",
        "$1::int + 1",
    ] {
        assert_eq!(evaluated(&db, sql), "unknown", "{sql}");
    }
    // Decided whatever is unknown in them.
    for (sql, expected) in [
        ("now() IS NULL AND false", "f"),
        ("CASE WHEN true THEN 1 ELSE twice(2) END", "1"),
        ("twice(NULL) IS NULL OR true", "t"),
    ] {
        assert_eq!(evaluated(&db, sql), expected, "{sql}");
    }
    // An error a condition nobody knows may skip isn't one.
    for sql in [
        "CASE WHEN now() IS NULL THEN 1 / 0 ELSE 1 END",
        "now() IS NULL AND 1 / 0 = 1",
        "COALESCE(twice(1), 1 / 0)",
    ] {
        assert_eq!(evaluated(&db, sql), "unknown", "{sql}");
    }
    // Long expressions exceed the budget.
    let long = format!("1{}", " + 1".repeat(MAX_NODES));
    assert_eq!(evaluated(&db, &long), "unknown");
}

#[test]
fn a_replaced_function_is_unknown() {
    let mut db = PgCatalog::new().unwrap();
    assert_eq!(evaluated(&db, "abs(-1)"), "1");
    db.apply_sql("ALTER FUNCTION pg_catalog.abs(int) VOLATILE;")
        .unwrap();
    assert_eq!(evaluated(&db, "abs(-1)"), "unknown");
    db.apply_sql(
        "CREATE FUNCTION public.lower(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 7';",
    )
    .unwrap();
    assert_eq!(evaluated(&db, "lower(1)"), "unknown");
    // The C function is strict still: it must not be given the NULL.
    db.apply_sql("ALTER FUNCTION pg_catalog.length(text) CALLED ON NULL INPUT;")
        .unwrap();
    assert_eq!(evaluated(&db, "length(NULL::text) = 3"), "unknown");
    assert_eq!(evaluated(&db, "length('abc') = 3"), "t");
}

/// The columns, parameters and variables of an expression, wherever they
/// come from, reach the evaluator with what its caller knows of them; the
/// others stay unknown and leave the rest standing.
#[test]
fn columns_parameters_and_variables_take_what_is_known_of_them() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE a (id int, x int, note text);
         CREATE TABLE b (id int, a_id int, price numeric(6,2));",
    )
    .unwrap();
    let attributes = |table: &str| {
        let (relid, _) = db
            .pg_class
            .iter()
            .find(|(_, c)| c.relname == table)
            .unwrap();
        db.attributes_of(*relid).to_vec()
    };
    let scope_of = |sources: &[(&str, &str)]| {
        let mut scope = Scope::default();
        for (alias, table) in sources {
            let name = crate::qualified_name::QualifiedName::new("public", *table);
            scope.add_dml_target(&db, alias, name, &attributes(table));
        }
        scope
    };
    // A join, a trigger's rows, a function's variables (columns of a
    // relation named as its block).
    let join = scope_of(&[("l", "a"), ("r", "b")]);
    let trigger = scope_of(&[("old", "a"), ("new", "a")]);
    let variables = scope_of(&[("fn", "b")]);
    let evaluate = |scope: &Scope, sql: &str, known: &[(&str, Option<&str>)]| {
        let node = expression(sql);
        let facts = |n: &ast::Node| {
            let name = match n {
                ast::Node::ColumnRef(c) => crate::expr::extract_string_fields(&c.fields).join("."),
                ast::Node::ParamRef(p) => format!("${}", p.number),
                _ => return None,
            };
            let (_, value) = known.iter().find(|(k, _)| *k == name)?;
            Some(value.map_or(Fact::Null, |v| Fact::Value(v.to_owned())))
        };
        let cooked = Cooker::over_scope(&db, scope, &node, &facts, |c| c.cook(&node)).unwrap();
        shown(Folder::executing(&db).outcome(&cooked))
    };
    for (scope, sql, known, expected) in [
        (
            &join,
            "l.x + r.a_id * 2",
            &[("l.x", Some("1")), ("r.a_id", Some("3"))][..],
            "7",
        ),
        (&join, "l.x + r.a_id", &[("l.x", Some("1"))], "unknown"),
        (&join, "r.price > 9.5", &[("r.price", Some("10.00"))], "t"),
        (&join, "l.x + 1", &[("l.x", None)], "NULL"),
        // What isn't known doesn't stop the rest.
        (&join, "r.price > 5 AND l.x = 2", &[("l.x", Some("1"))], "f"),
        (&join, "l.x IS NULL OR r.id = 1", &[("l.x", None)], "t"),
        (
            &join,
            "10 / l.x",
            &[("l.x", Some("0"))],
            "22012: division by zero",
        ),
        (
            &join,
            "r.id > 0 AND 10 / l.x = 1",
            &[("l.x", Some("0"))],
            "unknown",
        ),
        (
            &join,
            "l.x + $1",
            &[("l.x", Some("1")), ("$1", Some("41"))],
            "42",
        ),
        (&join, "$1::text IS NULL", &[("$1", None)], "t"),
        (&join, "$1::int + 1", &[], "unknown"),
        (
            &trigger,
            "NEW.x IS DISTINCT FROM OLD.x",
            &[("new.x", Some("1")), ("old.x", None)],
            "t",
        ),
        (
            &trigger,
            "NEW.x = OLD.x",
            &[("new.x", Some("1"))],
            "unknown",
        ),
        (&variables, "a_id % 2 = 0", &[("a_id", Some("4"))], "t"),
        (
            &variables,
            "fn.price::int + a_id",
            &[("fn.price", Some("2.50")), ("a_id", Some("1"))],
            "4",
        ),
    ] {
        assert_eq!(evaluate(scope, sql, known), expected, "{sql} {known:?}");
    }
}

/// What an execution gives depends on the session's settings, known when the
/// migrations declare them.
#[test]
fn dates_and_times_follow_the_settings_the_migrations_declare() {
    let run = |db: &PgCatalog, sql: &str| {
        let session = Session::of(db);
        shown(executed(&expression(sql), oid::TEXT, None, db, session))
    };
    let check = |settings: &str, expected: &[(&str, &str)]| {
        let mut db = PgCatalog::new().unwrap();
        // They would stay in the server's own database, for every test.
        db.skip_pg_sanity();
        db.apply_sql(settings).unwrap();
        for (sql, value) in expected {
            assert_eq!(run(&db, sql), *value, "{sql} after {settings}");
        }
    };
    const NOON: &str = "'2024-02-03 12:00+00'::timestamptz::text";
    const LOCAL: &str = "'2024-02-03 12:00'::timestamptz = '2024-02-03 15:00+00'";
    const LOCAL_TIME: &str = "'12:00'::timetz::text";
    // An abbreviation of the session's zone where it has no letters for its
    // time, else POSIX's offset, west of Greenwich.
    const NAMED: &str =
        "'2024-02-03 12:00+00'::timestamptz AT TIME ZONE '-03' = '2024-02-03 09:00'::timestamp";
    const NAMED_TIME: &str = "('12:00+00'::timetz AT TIME ZONE '-03')::text";
    const TRUNCATED: &str = "date_trunc('day', '2024-02-03 23:30+00'::timestamptz, '-03') \
                             = '2024-02-03 21:00+00'";
    // `initdb` writes DateStyle and TimeZone after the machine's locale and
    // zone, and a client sets any: only what is the same under all of them is
    // certain.
    check(
        "",
        &[
            ("'2/3/2024'::date::text", "unknown"),
            ("'2/3/2024'::date = '2024-02-03'", "unknown"),
            ("'2024-02-03'::date = 'Feb 3 2024'", "true"),
            (
                "'Feb 30 2024'::text::date::text",
                "22008: date/time field value out of range: \"Feb 30 2024\"",
            ),
            // An error under each of them, though not the same one.
            (
                "'42'::text::date::text",
                "22008: date/time field value out of range: \"42\"",
            ),
            ("interval '1 day ago'::text", "unknown"),
            ("interval '1 day ago' = '-1 day'", "true"),
            (NOON, "unknown"),
            (LOCAL, "unknown"),
            (LOCAL_TIME, "unknown"),
            (NAMED, "unknown"),
            (NAMED_TIME, "unknown"),
            (TRUNCATED, "unknown"),
            ("('12:00+00'::timetz AT LOCAL)::text", "unknown"),
            (
                "('2024-02-03 12:00+00'::timestamptz AT TIME ZONE '+0530')::text",
                "unknown",
            ),
            ("('{12:00}'::timetz[])[1:1]::text", "unknown"),
            ("('{12:00}'::timetz[])[1]::text", "unknown"),
            ("'12:00-03'::timetz::text", "12:00:00-03"),
            (
                "'2024-02-03 12:00+00'::timestamptz = '2024-02-03 15:00+03'",
                "true",
            ),
            (
                "'2024-02-30'::text::date::text",
                "22008: date/time field value out of range: \"2024-02-30\"",
            ),
        ],
    );
    check(
        "ALTER DATABASE postgres SET datestyle = 'SQL, DMY';
         ALTER DATABASE postgres SET intervalstyle = 'sql_standard';
         ALTER DATABASE postgres SET timezone = 'Etc/GMT+3';",
        &[
            ("'2/3/2024'::date::text", "02/03/2024"),
            ("'2/3/2024'::date = '2024-03-02'", "true"),
            ("interval '1 day ago'::text", "-1 0:00:00"),
            (NOON, "03/02/2024 09:00:00 -03"),
            (LOCAL, "true"),
            (LOCAL_TIME, "12:00:00-03"),
            (NAMED, "true"),
            (NAMED_TIME, "09:00:00-03"),
            ("('12:00+00'::timetz AT LOCAL)::text", "09:00:00-03"),
        ],
    );
    check(
        "ALTER DATABASE postgres SET timezone = 'America/Sao_Paulo';",
        &[(NAMED, "unknown"), (NAMED_TIME, "unknown")],
    );
    check(
        "ALTER DATABASE postgres SET timezone = 'UTC';",
        &[(NAMED, "false"), (NAMED_TIME, "15:00:00+03")],
    );
    // The migrations' own session isn't the application's.
    check(
        "SET datestyle = 'SQL, DMY'; SET TIME ZONE -3;",
        &[(NOON, "unknown"), (LOCAL, "unknown")],
    );
    // A new session applies `SQL` alone over the server's style, not over
    // the one of the session that declared it.
    check(
        "SET datestyle = 'ISO, DMY';
         ALTER DATABASE postgres SET datestyle = 'SQL';",
        &[
            ("'2/3/2024'::date = '2024-03-02'", "unknown"),
            ("'2/13/2024'::date = '2024-02-13'", "unknown"),
        ],
    );
    check(
        "SET datestyle = 'SQL, DMY';
         ALTER DATABASE postgres SET datestyle FROM CURRENT;",
        &[("'2/3/2024'::date::text", "02/03/2024")],
    );
    // An offset that changed over time.
    check(
        "ALTER DATABASE postgres SET timezone = 'America/Sao_Paulo';",
        &[
            (NOON, "unknown"),
            (LOCAL, "unknown"),
            (LOCAL_TIME, "unknown"),
            ("'2024-02-03'::date = '2024-2-3'", "true"),
        ],
    );
    // Numbers and bytes are printed as the settings say.
    const SUM: &str = "(0.1::float8 + 0.2::float8)::text";
    const POINT: &str = "'(0.1,0.30000000000000004)'::point::text";
    const BYTES: &str = r"'\x61ff'::bytea::text";
    check(
        "SET extra_float_digits = 0;",
        &[
            (SUM, "unknown"),
            (POINT, "unknown"),
            (BYTES, "unknown"),
            ("0.5::float8::text", "0.5"),
        ],
    );
    check(
        "ALTER DATABASE postgres SET extra_float_digits = 0;
         ALTER DATABASE postgres SET bytea_output = 'escape';",
        &[(SUM, "0.3"), (POINT, "(0.1,0.3)"), (BYTES, r"a\377")],
    );
    check(
        "CREATE ROLE reporting;
         ALTER ROLE reporting SET extra_float_digits = -2;",
        &[
            (SUM, "unknown"),
            ("0.5::float8::text", "0.5"),
            (BYTES, "unknown"),
        ],
    );
    // The application may connect as this role.
    check(
        "CREATE ROLE reporting;
         ALTER ROLE reporting SET datestyle = 'ISO, DMY';",
        &[
            ("'2/3/2024'::date::text", "unknown"),
            ("('2024-02-03'::date = '2024-2-3')::text", "true"),
        ],
    );
}

/// What a migration declares for new sessions is in effect in the next
/// migrations only if they run in another session.
#[test]
fn migrations_are_not_sure_of_the_settings_they_declared() {
    let bounds = |settings: &str, from: &str, to: &str| {
        let mut db = PgCatalog::new().unwrap();
        db.skip_pg_sanity();
        db.apply_sql("CREATE TABLE t (a date) PARTITION BY RANGE (a);")
            .unwrap();
        db.apply_sql(settings).unwrap();
        db.apply_sql(&format!(
            "CREATE TABLE t1 PARTITION OF t FOR VALUES FROM ('{from}') TO ('{to}');"
        ))
        .is_ok()
    };
    // Backwards read as MDY only, and as DMY only.
    let (mdy, dmy) = (("2/3/2024", "1/4/2024"), ("1/4/2024", "2/3/2024"));
    let declared = "ALTER DATABASE postgres SET datestyle = 'ISO, DMY';";
    assert!(!bounds("", mdy.0, mdy.1));
    assert!(bounds("", dmy.0, dmy.1));
    assert!(bounds(declared, mdy.0, mdy.1));
    assert!(bounds(declared, dmy.0, dmy.1));
    assert!(!bounds(declared, "2024-02-03", "2024-01-04"));
    let set = format!("{declared} SET datestyle = 'ISO, DMY';");
    assert!(bounds(&set, mdy.0, mdy.1));
    assert!(!bounds(&set, dmy.0, dmy.1));
    // Set in part, the rest is what the session started with.
    for set in [
        "SET datestyle = 'SQL';",
        "SET datestyle = 'DEFAULT';",
        "SELECT set_config('datestyle', 'SQL', false);",
    ] {
        let set = format!("{declared} {set}");
        assert!(bounds(&set, mdy.0, mdy.1), "{set}");
        assert!(bounds(&set, dmy.0, dmy.1), "{set}");
    }
}

/// A stable function is an execution's: the planner folds none.
#[test]
fn an_execution_runs_stable_functions() {
    let constants = [
        ("concat('a', NULL, 1, true)", "a1t"),
        ("concat_ws('-', 'a', NULL, 2.50)", "a-2.50"),
        ("format('%s is %L', 'x', 'it''s')", "x is 'it''s'"),
        ("format('%2$s%1$s%%', 1, date '2024-01-02')", "2024-01-021%"),
        ("format('%s')", "22023: too few arguments for format()"),
    ];
    let mut db = PgCatalog::new().unwrap();
    db.skip_pg_sanity();
    // (Whose value depends on no setting but for the date.)
    db.apply_sql("ALTER DATABASE postgres SET datestyle = 'ISO, MDY';")
        .unwrap();
    for (sql, expected) in constants {
        assert_eq!(evaluated(&db, sql), "unknown", "{sql}");
        let outcome = executed(&expression(sql), oid::TEXT, None, &db, Session::of(&db));
        assert_eq!(shown(outcome), expected, "{sql}");
    }
    #[cfg(feature = "pg_sanity")]
    check_on_server(&constants);
}

/// Arrays are taken apart and joined here, not by PostgreSQL's functions:
/// random expressions of them give what a server does.
#[cfg(feature = "pg_sanity")]
#[test]
fn array_operations_give_what_postgresql_gives() {
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    const CASES: usize = 4000;
    fn element(text: bool, rng: &mut StdRng) -> String {
        const WORDS: &[&str] = &["a", "", "NULL", "b c", r#"q"\\"#, "{x,y}", "é", "Z"];
        match (rng.random_range(0..6), text) {
            (0, _) => "NULL".to_owned(),
            (_, true) => format!("'{}'", WORDS[rng.random_range(0..WORDS.len())]),
            (_, false) => rng.random_range(-3..4).to_string(),
        }
    }
    /// A one-dimensional array, or one of `rows` rows of `columns`.
    fn array(text: bool, nested: bool, rng: &mut StdRng) -> String {
        let t = if text { "text" } else { "int4" };
        let constructed = |n: usize, rng: &mut StdRng| {
            let items: Vec<String> = (0..n).map(|_| element(text, rng)).collect();
            format!("ARRAY[{}]", items.join(", "))
        };
        let lower = rng.random_range(-2..4);
        let kind = if nested { 3..8 } else { 0..12 };
        match rng.random_range(kind) {
            0 => format!("NULL::{t}[]"),
            1 => format!("'{{}}'::{t}[]"),
            2 => format!("'[{lower}:{}]={{1,NULL,3}}'::{t}[]", lower + 2),
            3 => format!(
                "'[{lower}:{}][2:3]={{{{1,2}},{{NULL,4}}}}'::{t}[]",
                lower + 1
            ),
            4 => format!("'{{{{{{1,2}},{{3,4}}}},{{{{5,6}},{{7,8}}}}}}'::{t}[]"),
            5..=7 => {
                let columns = rng.random_range(1..3);
                let rows: Vec<String> = (0..rng.random_range(1..3))
                    .map(|_| constructed(columns, rng))
                    .collect();
                format!("ARRAY[{}]::{t}[]", rows.join(", "))
            }
            _ => {
                let n = rng.random_range(0..5);
                format!("{}::{t}[]", constructed(n, rng))
            }
        }
    }
    let mut rng = StdRng::seed_from_u64(19);
    let mut cases = Vec::new();
    const OPERATIONS: &[&str] = &[
        "[i]",
        "[i][j]",
        "[i:j]",
        "[:j]",
        "[i:]",
        "[i:j][k:l]",
        "a||b",
        "a||e",
        "e||a",
        "append",
        "prepend",
        "cat",
        "ndims",
        "cardinality",
        "length",
        "lower",
        "upper",
        "compare",
    ];
    for case in 0..CASES {
        let text = rng.random_bool(0.4);
        let t = if text { "text" } else { "int4" };
        let operation = OPERATIONS[case % OPERATIONS.len()];
        let nested = matches!(operation, "[i][j]" | "[i:j][k:l]");
        let a = array(text, nested, &mut rng);
        let b = array(text, false, &mut rng);
        let e = format!("{}::{t}", element(text, &mut rng));
        let [i, j, k, l] = std::array::from_fn(|_| rng.random_range(-1..4));
        let sql = match operation {
            "[i]" => format!("({a})[{i}]"),
            "[i][j]" => format!("({a})[{i}][{j}]"),
            "[i:j]" => format!("({a})[{i}:{j}]"),
            "[:j]" => format!("({a})[:{j}]"),
            "[i:]" => format!("({a})[{i}:]"),
            "[i:j][k:l]" => format!("({a})[{i}:{j}][{k}:{l}]"),
            "a||b" => format!("{a} || {b}"),
            "a||e" => format!("{a} || {e}"),
            "e||a" => format!("{e} || {a}"),
            "append" => format!("array_append({a}, {e})"),
            "prepend" => format!("array_prepend({e}, {a})"),
            "cat" => format!("array_cat({a}, {b})"),
            "ndims" | "cardinality" => format!(
                "{}({a})",
                if operation == "ndims" {
                    "array_ndims"
                } else {
                    operation
                }
            ),
            "length" | "lower" | "upper" => format!("array_{operation}({a}, {})", k.min(3)),
            _ => {
                let operator = ["=", "<>", "<", "<=", ">", ">="][rng.random_range(0..6)];
                let collate = if text { " COLLATE \"C\"" } else { "" };
                format!("({a}){collate} {operator} ({b}){collate}")
            }
        };
        cases.push((operation, sql));
    }

    let db = PgCatalog::new().unwrap();
    let known: Vec<(&str, &str, Outcome)> = cases
        .iter()
        .map(|(operation, sql)| {
            let outcome = constant(Some(&expression(sql)), &db);
            (*operation, sql.as_str(), outcome)
        })
        .filter(|(_, _, outcome)| !matches!(outcome, Outcome::Unknown))
        .collect();
    for operation in OPERATIONS {
        let values = known
            .iter()
            .filter(|(o, _, outcome)| o == operation && matches!(outcome, Outcome::Value(..)))
            .count();
        assert!(values >= 10, "{operation}: only {values} values");
    }
    let url = std::env::var("POSTGRES_URL").expect("POSTGRES_URL (scripts/run-pg-sanity.sh)");
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let wrong: Vec<String> = known
        .into_iter()
        .filter_map(|(_, sql, ours)| {
            // (`IS NULL` tells a NULL from an empty text.)
            let on_server = client.query_one(
                &format!("SELECT format('%s', x), x IS NULL FROM (SELECT {sql}) s (x)"),
                &[],
            );
            let on_server = match on_server {
                Ok(row) if row.get(1) => "NULL value".to_owned(),
                Ok(row) => row.get(0),
                Err(e) => e
                    .as_db_error()
                    .expect("an error of the server")
                    .code()
                    .code()
                    .to_owned(),
            };
            let ours = match ours {
                Outcome::Null => "NULL value".to_owned(),
                Outcome::Error(e) => e.sqlstate.clone(),
                outcome => shown(outcome),
            };
            (ours != on_server).then(|| format!("{sql}: {ours}, PostgreSQL: {on_server}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
