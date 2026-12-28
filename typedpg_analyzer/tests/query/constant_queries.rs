//! What a query's constants decide before it runs: the errors every
//! execution raises, the rows a table never takes, and the nullability of
//! what is computed. Each is checked against PostgreSQL by pg_sanity.

use crate::common::*;

fn setup() -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id int PRIMARY KEY, a int, n int NOT NULL DEFAULT 1, s text);
         CREATE DOMAIN pos AS int CHECK (VALUE > 0);
         CREATE DOMAIN nn AS int NOT NULL;
         CREATE TABLE c (id int, a int CHECK (abs(a) < 10), p pos, s text CHECK (length(s) > 1),
             d date CHECK (d >= '2024-01-01'), v numeric(4,1) CHECK (v < 10),
             CHECK (a + coalesce(id, 0) <> 7));
         CREATE TABLE df (id int, a int DEFAULT 5 - 5 CHECK (a > 0));
         CREATE TABLE dn (id int, a int DEFAULT nullif(1, 1) NOT NULL);
         CREATE TABLE dd (id int, p pos DEFAULT 0);
         CREATE TABLE ds (id int, d date DEFAULT '2024-02-30'::text::date);
         CREATE TABLE dv (id int, a int DEFAULT (random() * 0)::int CHECK (a > 0));
         CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a * 2) STORED CHECK (b < 10));
         CREATE TABLE gn (a int, b int GENERATED ALWAYS AS (nullif(a, 1)) STORED NOT NULL);
         CREATE TABLE gp (a int, b pos GENERATED ALWAYS AS (a - 1) STORED);
         CREATE TABLE gd (a int DEFAULT 5, b int GENERATED ALWAYS AS (a * 2) STORED CHECK (b < 10));
         CREATE TABLE gv (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL CHECK (b < 10));
         CREATE TABLE gz (a int, b int GENERATED ALWAYS AS (10 / a) STORED);
         CREATE TABLE pl (k int, v text) PARTITION BY LIST (k);
         CREATE TABLE pl1 PARTITION OF pl FOR VALUES IN (1, 2);
         CREATE TABLE pr (k date DEFAULT make_date(2025, 1, 1), v text) PARTITION BY RANGE (k);
         CREATE TABLE pr1 PARTITION OF pr FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
         CREATE FUNCTION fix() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN NEW.a := 1; RETURN NEW; END $$;
         CREATE TABLE tr (a int NOT NULL CHECK (a > 0), b int GENERATED ALWAYS AS (a * 2) STORED CHECK (b < 10));
         CREATE TRIGGER fix BEFORE INSERT ON tr FOR EACH ROW EXECUTE FUNCTION fix();",
    )
    .unwrap();
    db
}

/// Each statement is refused with PostgreSQL's message.
#[track_caller]
fn assert_refused(cases: &[(&str, &str)]) {
    let db = setup();
    for (sql, message) in cases {
        match db.analyze(sql) {
            Ok(_) => panic!("{sql}: accepted"),
            Err(e) => assert!(e.to_string().starts_with(message), "{sql}: {e}"),
        }
    }
}

#[track_caller]
fn assert_accepted(cases: &[&str]) {
    let db = setup();
    for sql in cases {
        if let Err(e) = db.analyze(sql) {
            panic!("{sql}: {e}");
        }
    }
}

/// Each statement's output columns, `true` for one that may be NULL.
#[track_caller]
fn assert_nullable(cases: &[(&str, &[bool])]) {
    let db = setup();
    for (sql, expected) in cases {
        let query = db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let nullable: Vec<bool> = query.columns.iter().map(|c| c.nullable).collect();
        assert_eq!(&nullable, expected, "{sql}");
    }
}

#[test]
fn a_call_that_always_fails_is_refused_wherever_it_is_planned() {
    let sqrt = "cannot take square root of a negative number";
    let date = "date field value out of range: 2024-02-30";
    assert_refused(&[
        ("SELECT sqrt(-1::numeric)", sqrt),
        ("SELECT make_date(2024, 2, 30)", date),
        ("SELECT make_date(2024, 2, 30) FROM t", date),
        ("SELECT 1 FROM t WHERE make_date(2024, 2, 30) > now()", date),
        ("SELECT id FROM t ORDER BY sqrt(-1::numeric)", sqrt),
        (
            "SELECT CASE WHEN a > 1 THEN sqrt(-1::numeric) END FROM t",
            sqrt,
        ),
        (
            "SELECT coalesce(a, make_date(2024, 2, 30) - current_date) FROM t",
            date,
        ),
        (
            "SELECT count(*) FILTER (WHERE sqrt(-1::numeric) > 1) FROM t",
            sqrt,
        ),
        ("SELECT * FROM t JOIN c ON sqrt(-1::numeric) > c.a", sqrt),
        ("SELECT * FROM (VALUES (sqrt(-1::numeric))) v(x)", sqrt),
        ("DELETE FROM t WHERE id = sqrt(-1::numeric)", sqrt),
        (
            "UPDATE t SET n = make_date(2024, 2, 30) - current_date",
            date,
        ),
        (
            "INSERT INTO t (id, a) VALUES (1, make_date(2024, 2, 30) - current_date)",
            date,
        ),
        (
            "SELECT substring('abc', 1, -1)",
            "negative substring length not allowed",
        ),
        ("SELECT chr(0)", "null character not permitted"),
        (
            "SELECT decode('zz', 'hex')",
            "invalid hexadecimal digit: \"z\"",
        ),
        (
            "SELECT make_time(25, 0, 0)",
            "time field value out of range: 25:00:00",
        ),
        (
            "SELECT int4range(3, 1)",
            "range lower bound must be less than or equal to range upper bound",
        ),
    ]);
    // Never planned, or never reached.
    assert_accepted(&[
        "WITH x AS (SELECT make_date(2024, 2, 30) d) SELECT 1",
        "SELECT CASE WHEN true THEN 1 ELSE sqrt(-1::numeric) END",
        "SELECT CASE 1 + 1 WHEN 3 THEN sqrt(-1::numeric) ELSE 1 END",
        "SELECT sqrt(a::numeric) FROM t",
    ]);
}

/// What only executing it raises — a conversion the planner doesn't fold —
/// fails where a row is surely computed.
#[test]
fn a_stable_conversion_that_fails_is_refused_where_a_row_is_sure() {
    assert_refused(&[
        (
            "SELECT '2024-02-30'::text::date",
            "date/time field value out of range: \"2024-02-30\"",
        ),
        (
            "SELECT '{1,2'::text::int[]",
            "malformed array literal: \"{1,2\"",
        ),
        (
            "SELECT (1 - 1)::pos",
            "value for domain pos violates check constraint \"pos_check\"",
        ),
        (
            "SELECT nullif(1, 1)::nn",
            "domain nn does not allow null values",
        ),
        (
            "INSERT INTO c (d) VALUES ('2024-02-30'::text::date)",
            "date/time field value out of range",
        ),
        (
            "INSERT INTO ds (id) VALUES (1)",
            "date/time field value out of range",
        ),
    ]);
    assert_accepted(&[
        "SELECT '2024-02-30'::text::date FROM t",
        "SELECT (1 - 1)::pos FROM t",
        "SELECT (2 - 1)::pos",
        "SELECT nullif(1, 2)::nn",
        "INSERT INTO ds (id, d) VALUES (1, NULL)",
    ]);
}

#[test]
fn an_insert_whose_row_a_constraint_rejects_is_refused() {
    let pos = "value for domain pos violates check constraint \"pos_check\"";
    assert_refused(&[
        (
            "INSERT INTO c (a) VALUES (-20)",
            "new row for relation \"c\" violates check constraint \"c_a_check\"",
        ),
        (
            "INSERT INTO c (a) SELECT 4 * -5",
            "new row for relation \"c\" violates check constraint \"c_a_check\"",
        ),
        (
            "INSERT INTO c (id, a) VALUES (3, 2 + 2)",
            "new row for relation \"c\" violates check constraint \"c_check\"",
        ),
        (
            "INSERT INTO c (s) VALUES (substr('abc', 3))",
            "new row for relation \"c\" violates check constraint \"c_s_check\"",
        ),
        (
            "INSERT INTO c (d) VALUES (make_date(2023, 5, 5))",
            "new row for relation \"c\" violates check constraint \"c_d_check\"",
        ),
        // Rounded to 10.0, as the column stores it.
        (
            "INSERT INTO c (v) VALUES (9.96)",
            "new row for relation \"c\" violates check constraint \"c_v_check\"",
        ),
        ("INSERT INTO c (p) VALUES (1 - 1)", pos),
        ("INSERT INTO c (id, p) VALUES (1, 1), (2, 2 - 2)", pos),
        (
            "INSERT INTO t (id, n) VALUES (1, nullif(2, 1 + 1))",
            "null value in column \"n\" of relation \"t\" violates not-null constraint",
        ),
        (
            "INSERT INTO pl VALUES (1 + 2, 'x')",
            "no partition of relation \"pl\" found for row",
        ),
        (
            "INSERT INTO pr VALUES (make_date(2025, 1, 1), 'x')",
            "no partition of relation \"pr\" found for row",
        ),
    ]);
    assert_accepted(&[
        "INSERT INTO c (a) VALUES (5)",
        "INSERT INTO c (a) VALUES (NULL)",
        "INSERT INTO c (a) VALUES ($1)",
        "INSERT INTO c (v) VALUES (9.94)",
        "INSERT INTO c (p) VALUES (2 - 1)",
        "INSERT INTO c (a) SELECT -20 WHERE false",
        "INSERT INTO c (a) SELECT -20 FROM t",
        "INSERT INTO pl VALUES (1 + 1, 'x')",
        "INSERT INTO t (id, n) VALUES (1, nullif(2, 1))",
    ]);
}

#[test]
fn a_default_or_a_generated_column_is_part_of_the_row() {
    let g = "new row for relation \"g\" violates check constraint \"g_b_check\"";
    assert_refused(&[
        (
            "INSERT INTO df (id) VALUES (1)",
            "new row for relation \"df\" violates check constraint \"df_a_check\"",
        ),
        (
            "INSERT INTO df (id, a) VALUES (1, DEFAULT)",
            "new row for relation \"df\" violates check constraint \"df_a_check\"",
        ),
        (
            "INSERT INTO df DEFAULT VALUES",
            "new row for relation \"df\" violates check constraint \"df_a_check\"",
        ),
        (
            "INSERT INTO dn (id) VALUES (1)",
            "null value in column \"a\" of relation \"dn\" violates not-null constraint",
        ),
        (
            "INSERT INTO dd (id) VALUES (1)",
            "value for domain pos violates check constraint \"pos_check\"",
        ),
        (
            "INSERT INTO pr (v) VALUES ('x')",
            "no partition of relation \"pr\" found for row",
        ),
        ("INSERT INTO g (a) VALUES (5)", g),
        ("INSERT INTO g (a, b) VALUES (2 + 3, DEFAULT)", g),
        (
            "INSERT INTO gn (a) VALUES (1)",
            "null value in column \"b\" of relation \"gn\" violates not-null constraint",
        ),
        (
            "INSERT INTO gn (a) VALUES (NULL)",
            "null value in column \"b\" of relation \"gn\" violates not-null constraint",
        ),
        (
            "INSERT INTO gp (a) VALUES (1)",
            "value for domain pos violates check constraint \"pos_check\"",
        ),
        (
            "INSERT INTO gd DEFAULT VALUES",
            "new row for relation \"gd\" violates check constraint \"gd_b_check\"",
        ),
        (
            "INSERT INTO gv (a) VALUES (5)",
            "new row for relation \"gv\" violates check constraint \"gv_b_check\"",
        ),
        ("INSERT INTO gz (a) VALUES (0)", "division by zero"),
        ("INSERT INTO gz (a) VALUES (1), (1 - 1)", "division by zero"),
    ]);
    assert_accepted(&[
        "INSERT INTO df (id, a) VALUES (1, 2)",
        "INSERT INTO dv (id) VALUES (1)",
        "INSERT INTO g (a) VALUES (4)",
        "INSERT INTO g (a) VALUES (NULL)",
        "INSERT INTO g (a) VALUES ($1)",
        "INSERT INTO gn (a) VALUES (2)",
        "INSERT INTO gd (a) VALUES (4)",
        "INSERT INTO gz (a) VALUES (2)",
    ]);
}

/// A BEFORE ROW trigger may change the row before its constraints read it.
#[test]
fn a_before_trigger_keeps_the_row_from_being_judged() {
    assert_accepted(&[
        "INSERT INTO tr (a) VALUES (-1)",
        "INSERT INTO tr (a) VALUES (NULL)",
        "INSERT INTO tr (a) VALUES (50)",
        "INSERT INTO tr DEFAULT VALUES",
    ]);
}

#[test]
fn what_constants_give_is_not_null() {
    assert_nullable(&[
        ("SELECT make_date(2024, 2, 29)", &[false]),
        ("SELECT make_date(2024, 2, 29) FROM t", &[false]),
        (
            "SELECT upper('a'), 'a' || 'b', array_length(ARRAY[1], 1)",
            &[false; 3],
        ),
        ("SELECT array_length('{}'::int[], 1)", &[true]),
        (
            "SELECT '{\"a\": 1}'::jsonb -> 'a', '{\"a\": 1}'::jsonb -> 'b'",
            &[false, true],
        ),
        ("SELECT nullif(1, 2), nullif(1, 1)", &[false, true]),
        ("SELECT make_date(a, 1, 1) FROM t", &[true]),
    ]);
}

#[test]
fn a_branch_never_taken_does_not_make_a_column_nullable() {
    assert_nullable(&[
        (
            "SELECT CASE WHEN 1 + 1 = 3 THEN NULL ELSE 'a' END",
            &[false],
        ),
        ("SELECT CASE WHEN 1 + 1 = 2 THEN 'a' END", &[false]),
        (
            "SELECT CASE WHEN n > 0 AND 1 + 1 = 3 THEN NULL ELSE 'a' END FROM t",
            &[false],
        ),
        (
            "SELECT CASE 1 + 1 WHEN 3 THEN NULL WHEN 2 THEN 'x' END",
            &[false],
        ),
        (
            "SELECT CASE 1 + 1 WHEN 2 THEN 'x' WHEN n THEN NULL END FROM t",
            &[false],
        ),
        ("SELECT CASE 1 + 1 WHEN 2 THEN NULL ELSE 'x' END", &[true]),
        (
            "SELECT CASE n WHEN 2 THEN NULL ELSE 'x' END FROM t",
            &[true],
        ),
        (
            "SELECT CASE 1 + 1 WHEN n THEN NULL ELSE 'x' END FROM t",
            &[true],
        ),
    ]);
}

/// A query whose WHERE is never TRUE yields no row, so no NULL — unless it
/// is an aggregate, whose one row an empty input makes, or something around
/// it makes a NULL of the missing row.
#[test]
fn a_query_without_rows_does_not_make_a_column_nullable() {
    assert_nullable(&[
        ("SELECT a FROM t WHERE 1 + 1 = 3", &[false]),
        ("SELECT a FROM t WHERE id = 1 AND NULL", &[true]),
        (
            "SELECT a FROM t WHERE id = 1 AND 1 + 1 = 3 UNION SELECT 1",
            &[false],
        ),
        (
            "SELECT x FROM (SELECT NULL::int AS x WHERE 1 + 1 = 3 UNION ALL SELECT 1) q",
            &[false],
        ),
        (
            "WITH q AS (SELECT a AS x FROM t WHERE false UNION ALL SELECT 1) SELECT x FROM q",
            &[false],
        ),
        (
            "SELECT a FROM t GROUP BY a HAVING 1 + 1 = 3 UNION SELECT 1",
            &[false],
        ),
        ("SELECT a FROM t WHERE false GROUP BY a", &[false]),
        ("SELECT max(a) FROM t WHERE 1 + 1 = 3", &[true]),
        (
            "SELECT max(a) FROM t WHERE 1 + 1 = 3 UNION SELECT 1",
            &[true],
        ),
        (
            "SELECT a FROM t WHERE false GROUP BY GROUPING SETS ((a), ())",
            &[true],
        ),
        ("SELECT (SELECT 1 WHERE 1 + 1 = 3)", &[true]),
        ("SELECT (SELECT n FROM t WHERE false)", &[true]),
        (
            "SELECT t.id, u.id FROM t LEFT JOIN t u ON 1 + 1 = 3",
            &[false, true],
        ),
        (
            "SELECT y FROM t LEFT JOIN (SELECT a AS y FROM t WHERE 1 + 1 = 3) q ON true",
            &[true],
        ),
        ("SELECT a FROM t WHERE 1 + 1 = 2", &[true]),
    ]);
}
