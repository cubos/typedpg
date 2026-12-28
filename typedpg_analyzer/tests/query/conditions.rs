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
