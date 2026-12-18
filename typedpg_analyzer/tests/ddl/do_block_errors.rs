//! A `DO` block, or a procedure's body, runs as a function: what PostgreSQL
//! certainly refuses there — a statement PreventInTransactionBlock keeps to
//! the top level, a `FOR` loop whose step isn't positive or whose bounds are
//! NULL — fails the migration with PostgreSQL's message, unless a `WHEN
//! OTHERS` handler around it catches the error. A statement in a branch that
//! may not run fails nothing.

use crate::common::*;

const SETUP: &str = "CREATE TABLE t (a int);
     CREATE INDEX ti ON t (a);
     CREATE TABLE pt (a int) PARTITION BY LIST (a);
     CREATE TABLE p1 PARTITION OF pt FOR VALUES IN (1);
     CREATE INDEX pti ON pt (a);";

/// Apply [`SETUP`] then `sql`, with the migration runner's `use_transaction`
/// when given: the error `sql` fails with.
#[track_caller]
fn error_of(runner: Option<bool>, sql: &str) -> String {
    let mut db = PgCatalog::new().unwrap();
    if let Some(use_transaction) = runner {
        // The mirror sends a migration as one query, not as the runner does.
        db.skip_pg_sanity();
        db.set_migrations_use_transaction(use_transaction);
    }
    db.apply_sql(SETUP).unwrap();
    db.apply_sql(sql).expect_err(sql).to_string()
}

#[track_caller]
fn accepted(sql: &str) -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(SETUP).unwrap();
    if let Err(err) = db.apply_sql(sql) {
        panic!("{sql}\n  got: {err}");
    }
    db
}

/// [`accepted`] for a block PostgreSQL may well fail, which the analyzer
/// can't tell: the mirror is not asked.
#[track_caller]
fn accepted_uncertain(sql: &str) {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(SETUP).unwrap();
    db.skip_pg_sanity();
    if let Err(err) = db.apply_sql(sql) {
        panic!("{sql}\n  got: {err}");
    }
}

#[test]
fn a_statement_refused_in_a_function_fails_the_do_block() {
    for (body, what) in [
        ("VACUUM t;", "VACUUM"),
        ("VACUUM (ANALYZE) t;", "VACUUM"),
        ("VACUUM no_such_table;", "VACUUM"),
        ("EXECUTE 'VACUUM t';", "VACUUM"),
        ("EXECUTE format('VACUUM %I', 't');", "VACUUM"),
        ("REINDEX TABLE CONCURRENTLY t;", "REINDEX CONCURRENTLY"),
        ("REINDEX INDEX CONCURRENTLY ti;", "REINDEX CONCURRENTLY"),
        ("REINDEX TABLE pt;", "REINDEX TABLE"),
        ("REINDEX INDEX pti;", "REINDEX INDEX"),
        ("REINDEX SCHEMA public;", "REINDEX SCHEMA"),
        (
            "ALTER TABLE pt DETACH PARTITION p1 CONCURRENTLY;",
            "ALTER TABLE ... DETACH CONCURRENTLY",
        ),
        (
            "EXECUTE 'ALTER TABLE pt DETACH PARTITION p1 CONCURRENTLY';",
            "ALTER TABLE ... DETACH CONCURRENTLY",
        ),
        (
            "CREATE INDEX CONCURRENTLY tc ON t (a);",
            "CREATE INDEX CONCURRENTLY",
        ),
        ("DROP INDEX CONCURRENTLY ti;", "DROP INDEX CONCURRENTLY"),
        ("DISCARD ALL;", "DISCARD ALL"),
        ("ALTER SYSTEM SET work_mem = '8MB';", "ALTER SYSTEM"),
    ] {
        let sql = format!("DO $$ BEGIN {body} END $$");
        let err = error_of(None, &sql);
        let msg = format!("{what} cannot be executed from a function or procedure");
        assert!(err.starts_with(&msg), "{sql}\n  want: {msg}\n  got: {err}");
    }
}

#[test]
fn the_message_is_the_one_of_the_migrations_context() {
    let block = "DO $$ BEGIN VACUUM t; END $$;";
    // One statement of its own: not in a transaction block.
    let alone = "VACUUM cannot be executed from a function or procedure";
    // A block with exception handlers runs its body in a subtransaction
    // (whose statement fails inside the implicit block it makes); once the
    // block is over, the statement is alone again.
    let after_guarded = "DO $$ BEGIN BEGIN PERFORM 1; EXCEPTION WHEN others THEN NULL; END; \
                         VACUUM t; END $$";
    // The migration's transaction, or the implicit block of a query of
    // several statements.
    let in_block = "VACUUM cannot run inside a transaction block";
    for (runner, sql, msg) in [
        (None, block.to_owned(), alone),
        (None, format!("SELECT 1; {block}"), in_block),
        (Some(true), block.to_owned(), in_block),
        (Some(true), format!("-- no-transaction\n{block}"), alone),
        (Some(false), format!("SELECT 1; {block}"), alone),
        (None, after_guarded.to_owned(), alone),
    ] {
        let err = error_of(runner, &sql);
        assert!(err.starts_with(msg), "{sql}\n  want: {msg}\n  got: {err}");
    }
}

#[test]
fn a_called_procedure_runs_as_a_function_too() {
    for (procedure, msg) in [
        (
            "CREATE PROCEDURE pr() LANGUAGE plpgsql AS $$ BEGIN VACUUM t; END $$",
            "VACUUM cannot be executed from a function or procedure",
        ),
        (
            "CREATE PROCEDURE pr() LANGUAGE plpgsql AS $$ BEGIN \
             EXECUTE 'ALTER TABLE pt DETACH PARTITION p1 CONCURRENTLY'; END $$",
            "ALTER TABLE ... DETACH CONCURRENTLY cannot be executed from a function or procedure",
        ),
        (
            "CREATE PROCEDURE pr() LANGUAGE sql AS $$ REINDEX TABLE pt $$",
            "REINDEX TABLE cannot be executed from a function or procedure",
        ),
    ] {
        for call in ["CALL pr()", "DO $$ BEGIN CALL pr(); END $$"] {
            let mut db = PgCatalog::new().unwrap();
            db.apply_sql(SETUP).unwrap();
            db.apply_sql(procedure).unwrap();
            let err = db.apply_sql(call).expect_err(call).to_string();
            assert!(err.starts_with(msg), "{call}\n  want: {msg}\n  got: {err}");
        }
    }
}

#[test]
fn what_postgres_runs_in_a_function_stays_accepted() {
    for body in [
        "REINDEX TABLE t;",
        "REINDEX INDEX ti;",
        "LOCK TABLE t;",
        "DISCARD PLANS;",
        "ANALYZE t;",
        "EXECUTE 'REINDEX TABLE t';",
    ] {
        accepted(&format!("DO $$ BEGIN {body} END $$"));
    }
}

#[test]
fn a_handler_catches_the_error_and_its_effect_is_undone() {
    // The handler runs, certainly: the table it creates is there; the
    // partition is still attached, so detaching it again works and a
    // partition for the same values overlaps it.
    let db = accepted(
        "DO $$
         BEGIN
           ALTER TABLE pt DETACH PARTITION p1 CONCURRENTLY;
         EXCEPTION WHEN others THEN
           CREATE TABLE handled (a int);
         END $$",
    );
    assert!(db.resolve_table(Some("public"), "handled").is_some());
    let err = try_apply(&[
        ("0001.sql", SETUP),
        (
            "0002.sql",
            "DO $$ BEGIN ALTER TABLE pt DETACH PARTITION p1 CONCURRENTLY; \
             EXCEPTION WHEN others THEN NULL; END $$",
        ),
        (
            "0003.sql",
            "CREATE TABLE p1b PARTITION OF pt FOR VALUES IN (1)",
        ),
    ])
    .expect_err("p1 is still attached");
    assert!(
        err.to_string()
            .starts_with("partition \"p1b\" would overlap partition \"p1\""),
        "{err}"
    );
    build_db(&[
        ("0001.sql", SETUP),
        (
            "0002.sql",
            "DO $$ BEGIN EXECUTE 'VACUUM t'; ALTER TABLE pt DETACH PARTITION p1 CONCURRENTLY; \
             EXCEPTION WHEN others THEN NULL; END $$",
        ),
        ("0003.sql", "ALTER TABLE pt DETACH PARTITION p1"),
    ]);
}

#[test]
fn another_condition_or_a_branch_that_may_not_run_fails_nothing() {
    // Whether `division_by_zero` matches the error isn't decided: the
    // block is uncertain (PostgreSQL fails it).
    accepted_uncertain("DO $$ BEGIN VACUUM t; EXCEPTION WHEN division_by_zero THEN NULL; END $$");
    // Branches the analyzer can't decide (`t` is empty: none runs).
    for sql in [
        "DO $$ BEGIN IF EXISTS (SELECT FROM t) THEN VACUUM t; END IF; END $$",
        "DO $$ DECLARE r record; BEGIN FOR r IN SELECT a FROM t LOOP \
         EXECUTE 'VACUUM t'; END LOOP; END $$",
        "DO $$ BEGIN IF NOT EXISTS (SELECT FROM t) THEN RETURN; END IF; \
         ALTER TABLE pt DETACH PARTITION p1 CONCURRENTLY; END $$",
    ] {
        accepted(sql);
    }
}

#[test]
fn a_for_loop_whose_step_or_bounds_fail_fails_the_do_block() {
    for (header, msg) in [
        (
            "1..3 BY 0",
            "BY value of FOR loop must be greater than zero",
        ),
        (
            "1..3 BY -1",
            "BY value of FOR loop must be greater than zero",
        ),
        (
            "REVERSE 3..1 BY 0",
            "BY value of FOR loop must be greater than zero",
        ),
        ("1..3 BY NULL", "BY value of FOR loop cannot be null"),
        ("NULL..3", "lower bound of FOR loop cannot be null"),
        ("1..NULL", "upper bound of FOR loop cannot be null"),
        // A literal fails once the values before it are known.
        (
            "s..3 BY 0",
            "BY value of FOR loop must be greater than zero",
        ),
        // The lower bound is checked first.
        ("NULL..3 BY 0", "lower bound of FOR loop cannot be null"),
        // A loop that would never run still checks its step.
        (
            "5..1 BY 0",
            "BY value of FOR loop must be greater than zero",
        ),
    ] {
        let sql = format!(
            "DO $$ DECLARE s int := 0; n int; BEGIN FOR i IN {header} LOOP NULL; END LOOP; END $$"
        );
        let err = error_of(None, &sql);
        assert!(err.starts_with(msg), "{sql}\n  want: {msg}\n  got: {err}");
    }
}

#[test]
fn a_for_loop_the_analyzer_cant_decide_or_a_handler_catches_is_accepted() {
    for sql in [
        // A step it doesn't know (1: `t` is empty).
        "DO $$ BEGIN FOR i IN 1..3 BY (SELECT count(*) FROM t)::int + 1 LOOP NULL; END LOOP; END $$",
        "DO $$ BEGIN FOR i IN 1..3 BY 0 LOOP NULL; END LOOP; \
         EXCEPTION WHEN others THEN NULL; END $$",
        "DO $$ BEGIN IF EXISTS (SELECT FROM t) THEN \
         FOR i IN 1..3 BY 0 LOOP NULL; END LOOP; END IF; END $$",
        "DO $$ BEGIN FOR i IN 1..3 BY 2 LOOP NULL; END LOOP; END $$",
    ] {
        accepted(sql);
    }
    // A step or a bound a variable or an expression gives — even one
    // PostgreSQL certainly fails on — is not refused: only a literal is.
    for sql in [
        "DO $$ DECLARE s int := 0; BEGIN FOR i IN 1..3 BY s LOOP NULL; END LOOP; END $$",
        "DO $$ DECLARE n int; BEGIN FOR i IN 1..n LOOP NULL; END LOOP; END $$",
        "DO $$ BEGIN FOR i IN 1..3 BY 1 - 1 LOOP NULL; END LOOP; END $$",
        "DO $$ BEGIN FOR i IN 1..3 BY NULL::int + 1 LOOP NULL; END LOOP; END $$",
        // A lower bound it doesn't know comes first: whether it is NULL
        // decides the error.
        "DO $$ BEGIN FOR i IN (SELECT max(a) FROM t)..3 BY 0 LOOP NULL; END LOOP; END $$",
    ] {
        accepted_uncertain(sql);
    }
}
