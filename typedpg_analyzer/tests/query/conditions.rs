//! One condition is one answer, wherever PostgreSQL evaluates it: a WHERE, a
//! CHECK, a trigger's WHEN, a PL/pgSQL IF.

use crate::common::*;

/// Conditions over an `int` `a`, the value it has, and what they are: TRUE,
/// FALSE or NULL.
const CONDITIONS: &[(&str, &str, Option<bool>)] = &[
    ("{a} = 5", "5", Some(true)),
    ("{a} = 5", "NULL", None),
    ("{a} <> 5", "5", Some(false)),
    ("{a} > 3 AND {a} < 10", "5", Some(true)),
    ("{a} + 1 = 6", "5", Some(true)),
    ("{a} * 2 + 1 = 10", "5", Some(false)),
    ("abs({a}) = 5", "-5", Some(true)),
    ("{a} % 2 = 0", "5", Some(false)),
    // NULL.
    ("{a} IS NULL", "NULL", Some(true)),
    ("{a} IS NOT NULL", "NULL", Some(false)),
    ("{a} = 5 OR {a} IS NULL", "NULL", Some(true)),
    ("{a} = 5 AND {a} IS NOT NULL", "NULL", Some(false)),
    ("NOT {a} = 5", "NULL", None),
    ("{a} IS DISTINCT FROM 5", "NULL", Some(true)),
    ("{a} IS NOT DISTINCT FROM 5", "NULL", Some(false)),
    ("({a} = 5) IS NOT TRUE", "NULL", Some(true)),
    ("({a} = 5) IS UNKNOWN", "NULL", Some(true)),
    ("{a} IN (1, 2, NULL)", "5", None),
    ("{a} IN (1, 5, NULL)", "5", Some(true)),
    ("{a} NOT IN (1, 2)", "5", Some(true)),
    ("COALESCE({a}, 7) = 7", "NULL", Some(true)),
    ("NULLIF({a}, 5) IS NULL", "5", Some(true)),
    // Literals read as another type.
    ("{a} = '5'", "5", Some(true)),
    ("{a} = ' 5 '", "5", Some(true)),
    ("{a} = '5'::bigint", "5", Some(true)),
    ("{a} < 5.5", "5", Some(true)),
    ("{a} = '5.0'::numeric", "5", Some(true)),
    ("{a}::text = '5'", "5", Some(true)),
    ("{a} = 5.4::int", "5", Some(true)),
    ("{a}::numeric / 2 = 2.50", "5", Some(true)),
    ("{a} = ANY ('{1,5}')", "5", Some(true)),
    ("{a} <> ALL (ARRAY[1, 5])", "5", Some(false)),
    // Other types and functions.
    ("{a} BETWEEN 1 AND 9", "5", Some(true)),
    ("{a} BETWEEN SYMMETRIC 9 AND 1", "5", Some(true)),
    ("date '2024-02-29' + {a} > '2024-03-04'", "5", Some(true)),
    ("round({a} / 2.0) = 3", "5", Some(true)),
    ("'x' || {a} = 'x5'", "5", Some(true)),
    ("length(repeat('ab', {a})) = 10", "5", Some(true)),
    ("num_nulls({a}, 1) = 1", "NULL", Some(true)),
    (
        "CASE WHEN {a} > 3 THEN {a} = 5 ELSE false END",
        "5",
        Some(true),
    ),
    ("CASE {a} WHEN 5 THEN 'five' END = 'five'", "5", Some(true)),
    ("(ARRAY[1, {a}])[2] = 5", "5", Some(true)),
    (
        "ARRAY['x', 'y,z'] || ARRAY['w'] = '{x,\"y,z\",w}'",
        "5",
        Some(true),
    ),
    // What isn't evaluated raises nothing.
    (
        "CASE WHEN {a} <> 0 THEN 1 / {a} = 1 ELSE true END",
        "0",
        Some(true),
    ),
];

#[test]
fn a_condition_is_the_same_wherever_it_is_evaluated() {
    let mut schema = String::from(
        "CREATE DOMAIN filled AS int NOT NULL;
         CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN NEW.v := 1; RETURN NEW; END $$;
         CREATE TABLE when_true (v int);
         CREATE TABLE otherwise (v int);
         CREATE ROLE cond_true;
         CREATE ROLE cond_otherwise;
         GRANT INSERT ON when_true TO cond_true;
         GRANT INSERT ON otherwise TO cond_otherwise;",
    );
    for (i, (condition, value, _)) in CONDITIONS.iter().enumerate() {
        let of = |a: &str| condition.replace("{a}", a);
        schema.push_str(&format!(
            "CREATE TABLE checked{i} (a int, CHECK ({check}));
             CREATE TABLE fired{i} (a int, v int NOT NULL);
             CREATE TRIGGER fill BEFORE INSERT ON fired{i} FOR EACH ROW WHEN ({when})
                 EXECUTE FUNCTION fill();
             CREATE FUNCTION branch{i}() RETURNS void LANGUAGE plpgsql AS $$
             BEGIN
                 IF ({branch}) THEN INSERT INTO when_true VALUES (1);
                 ELSE INSERT INTO otherwise VALUES (1);
                 END IF;
             END $$;",
            check = of("a"),
            when = of("NEW.a"),
            branch = of(&format!("({value})::int")),
        ));
    }
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(&schema).unwrap();

    let mut wrong = Vec::new();
    for (i, (condition, value, expected)) in CONDITIONS.iter().enumerate() {
        let accepted = |sql: String| db.analyze(&sql).is_ok();
        let runs = |role: &str| db.analyze_as(&format!("SELECT branch{i}()"), role).is_ok();
        let holds = *expected == Some(true);
        for (place, got, expected) in [
            (
                "WHERE",
                !accepted(format!(
                    "SELECT NULL::filled AS x FROM (SELECT {value}::int AS a) s WHERE {}",
                    condition.replace("{a}", "a")
                )),
                holds,
            ),
            (
                "CHECK",
                accepted(format!("INSERT INTO checked{i} VALUES ({value})")),
                *expected != Some(false),
            ),
            (
                "WHEN",
                accepted(format!("INSERT INTO fired{i} VALUES ({value}, NULL)")),
                holds,
            ),
            ("IF", runs("cond_true"), holds),
            ("IF ... ELSE", runs("cond_otherwise"), !holds),
        ] {
            if got != expected {
                wrong.push(format!(
                    "{place}: {condition} of {value} isn't {expected:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A routine's body runs under its caller's settings, its own `SET` clause and
/// what it sets itself: a condition they change isn't decided.
#[test]
fn a_condition_in_a_routine_knows_no_setting() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE when_true (v int);
         CREATE TABLE otherwise (v int);
         CREATE ROLE routine_true;
         CREATE ROLE routine_both;
         GRANT INSERT ON when_true TO routine_true, routine_both;
         GRANT INSERT ON otherwise TO routine_both;
         CREATE FUNCTION its_clause() RETURNS void LANGUAGE plpgsql
             SET intervalstyle = 'iso_8601' AS $$
         BEGIN
             IF interval '1 day'::text = '1 day' THEN INSERT INTO when_true VALUES (1);
             ELSE INSERT INTO otherwise VALUES (1);
             END IF;
         END $$;
         CREATE FUNCTION its_body() RETURNS void LANGUAGE plpgsql AS $$
         BEGIN
             SET LOCAL intervalstyle = 'iso_8601';
             IF interval '1 day'::text = '1 day' THEN INSERT INTO when_true VALUES (1);
             ELSE INSERT INTO otherwise VALUES (1);
             END IF;
         END $$;
         CREATE FUNCTION no_setting() RETURNS void LANGUAGE plpgsql
             SET intervalstyle = 'iso_8601' AS $$
         BEGIN
             IF interval '1 day' = '24 hours' THEN INSERT INTO when_true VALUES (1);
             ELSE INSERT INTO otherwise VALUES (1);
             END IF;
         END $$;",
    )
    .unwrap();
    for routine in ["its_clause", "its_body"] {
        let sql = format!("SELECT {routine}()");
        let error = db.analyze_as(&sql, "routine_true").unwrap_err().to_string();
        assert!(
            error.contains("permission denied for table otherwise"),
            "{sql}: {error}"
        );
        db.analyze_as(&sql, "routine_both").unwrap();
    }
    db.analyze_as("SELECT no_setting()", "routine_true")
        .unwrap();
}

/// A client sets how intervals, floats and bytes are printed without a
/// migration telling: no column is NOT NULL because of the default.
#[test]
fn a_filter_on_what_a_setting_prints_proves_nothing_undeclared() {
    let schema = "CREATE TABLE printed (i interval, f float8, b bytea);";
    let filters = [
        ("i", "coalesce(i, interval '1 day')::text <> '1 day'"),
        (
            "f",
            "coalesce(f, 1.0::float8 / 3)::text <> '0.3333333333333333'",
        ),
        ("b", r"coalesce(b, '\x61'::bytea)::text <> '\x61'"),
    ];
    let nullable = |db: &PgCatalog, column: &str, filter: &str| {
        let sql = format!("SELECT {column} FROM printed WHERE {filter}");
        db.analyze(&sql).unwrap().columns[0].nullable
    };
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(schema).unwrap();
    for (column, filter) in filters {
        assert!(nullable(&db, column, filter), "{filter}");
    }
    // What no setting changes is known.
    assert!(!nullable(
        &db,
        "i",
        "coalesce(i, interval '1 day') <> '1 day'"
    ));

    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(&format!(
        "{schema}
         ALTER DATABASE postgres SET intervalstyle = 'postgres';
         ALTER DATABASE postgres SET extra_float_digits = 1;
         ALTER DATABASE postgres SET bytea_output = 'hex';"
    ))
    .unwrap();
    for (column, filter) in filters {
        assert!(!nullable(&db, column, filter), "{filter}");
    }
}

/// A view reads its literals as it is created, in a zone nobody declared.
#[test]
fn a_views_literal_is_read_in_the_servers_zone() {
    let view = "CREATE TABLE t (at timestamptz);
         CREATE VIEW v AS SELECT at FROM t
             WHERE coalesce(at, '2024-01-01 00:00') <> '2024-01-01 00:00+00';";
    for (set, nullable) in [("", true), ("SET TimeZone = 'UTC';", false)] {
        let mut db = PgCatalog::new().unwrap();
        if nullable {
            // The mirror's server is one of a known zone, under which it has
            // read the literal it prints: its query proves more than what is
            // known of every server. `eval_oracle.rs` runs such views on
            // servers of other zones.
            db.skip_pg_sanity();
        }
        db.apply_sql(&format!("{set} {view}")).unwrap();
        let query = db.analyze("SELECT at FROM v").unwrap();
        assert_eq!(query.columns[0].nullable, nullable, "{set}");
    }
}

/// A cast to the domain a column already is does nothing to it.
#[test]
fn a_cast_to_the_columns_own_domain_keeps_what_a_filter_proves() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE DOMAIN pos AS int CHECK (VALUE > 0);
         CREATE TABLE t (p pos);",
    )
    .unwrap();
    for sql in [
        "SELECT p FROM t WHERE nullif(p, 3) = 5",
        "SELECT p FROM t WHERE nullif(p::pos, 3) = 5",
    ] {
        assert!(!db.analyze(sql).unwrap().columns[0].nullable, "{sql}");
    }
}
