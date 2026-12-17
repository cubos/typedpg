//! Reasoning with CHECK constraints and what PG implies like them: the
//! shapes a constraint is read in (NOT, an iff between conditions, IS
//! DISTINCT FROM, CASE, BETWEEN, `coalesce(…) IS NOT NULL`), the facts a
//! query adds (`<>`, IN lists, `= ANY`, orderings, a simple CASE's arms),
//! constraints combined with each other and split into cases, partition
//! bounds, `MATCH FULL` foreign keys, and a CASE without ELSE whose WHENs
//! cover every case. Every NOT NULL below is checked against PostgreSQL 18
//! by the pg_sanity soundness oracle, over rows that satisfy the
//! constraints; the near misses stay nullable.

use crate::common::*;

fn setup() -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TYPE st AS ENUM ('a', 'b');
         CREATE TABLE c1 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK ((kind = 'a') = (a_id IS NOT NULL)));
         CREATE TABLE c5 (id int PRIMARY KEY, status text NOT NULL, done_at int,
             CHECK ((status = 'a') <> (done_at IS NULL)));
         CREATE TABLE c11 (id int PRIMARY KEY, a_id int, b_id int,
             CHECK ((a_id IS NULL) <> (b_id IS NULL)));
         CREATE TABLE p9 (id int PRIMARY KEY, deleted_at int, deleted_by int,
             CHECK ((deleted_at IS NULL) = (deleted_by IS NULL)));
         CREATE TABLE c4 (id int PRIMARY KEY, lvl int NOT NULL, a_id int,
             CHECK (lvl < 2 OR a_id IS NOT NULL));
         CREATE TABLE par (id int NOT NULL, a int, CHECK (a IS NOT NULL OR id < 0));
         CREATE TABLE c9 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (NOT (kind = 'a' AND a_id IS NULL)));
         CREATE TABLE c3 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (kind IS DISTINCT FROM 'a' OR a_id IS NOT NULL));
         CREATE TABLE c2 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (CASE WHEN kind = 'a' THEN a_id IS NOT NULL ELSE true END));
         CREATE TABLE p3 (id int PRIMARY KEY, a int, b int, CHECK (coalesce(a, b) IS NOT NULL));
         CREATE TABLE c6 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (kind <> 'a' OR a_id IS NOT NULL));
         CREATE TABLE c10 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (kind = 'a' AND a_id IS NOT NULL OR kind = 'b' AND a_id IS NULL));
         CREATE TABLE c12 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (kind NOT IN ('a', 'b') OR a_id IS NOT NULL));
         CREATE TABLE p5 (id int PRIMARY KEY, kind text NOT NULL CHECK (kind IN ('a', 'b')),
             a_id int, b_id int,
             CHECK (kind <> 'a' OR a_id IS NOT NULL), CHECK (kind <> 'b' OR b_id IS NOT NULL));
         CREATE TABLE c14 (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (kind = 'a'), CHECK (kind <> 'a' OR a_id IS NOT NULL));
         CREATE TABLE cn (id int PRIMARY KEY, kind text NOT NULL, a_id int,
             CHECK (kind IN ('a', NULL) OR a_id IS NOT NULL));
         CREATE TABLE nk (id int PRIMARY KEY, kind text, a_id int,
             CHECK (kind <> 'a' OR a_id IS NOT NULL));
         CREATE TABLE dt (id int PRIMARY KEY, d date NOT NULL, x int,
             CHECK (d <> 'today' OR x IS NOT NULL), CHECK (d NOT IN ('today', 'tomorrow') OR x IS NOT NULL));
         CREATE TABLE ci (id int PRIMARY KEY, kind text COLLATE \"C\" NOT NULL, a_id int,
             CHECK (kind <> 'a' OR a_id IS NOT NULL));
         CREATE TABLE p7 (id int PRIMARY KEY, s st NOT NULL, done_at int);
         CREATE TABLE p7n (id int PRIMARY KEY, s st, done_at int);
         CREATE TABLE p8 (id int PRIMARY KEY, active boolean NOT NULL, x int);
         CREATE TABLE t (id int PRIMARY KEY, a int NOT NULL, b int, flag bool NOT NULL);
         CREATE TABLE pr (id int, d date, v int) PARTITION BY RANGE (d);
         CREATE TABLE pr_2000 PARTITION OF pr FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');
         CREATE TABLE pr_2001 PARTITION OF pr FOR VALUES FROM ('2001-01-01') TO ('2002-01-01');
         CREATE TABLE pl (id int, kind text, v int) PARTITION BY LIST (kind);
         CREATE TABLE pl_a PARTITION OF pl FOR VALUES IN ('a');
         CREATE TABLE pl_b PARTITION OF pl FOR VALUES IN ('b', 'c');
         CREATE TABLE pl_n PARTITION OF pl FOR VALUES IN (NULL);
         CREATE TABLE pl2 (id int, kind text, v int, CHECK (kind <> 'a' OR v IS NOT NULL))
             PARTITION BY LIST (kind);
         CREATE TABLE pl2_a PARTITION OF pl2 FOR VALUES IN ('a');
         CREATE TABLE pl2_d PARTITION OF pl2 DEFAULT;
         CREATE TABLE pr2 (id int, a int, b int) PARTITION BY RANGE (a, b);
         CREATE TABLE pr2_1 PARTITION OF pr2 FOR VALUES FROM (0, 0) TO (10, 10);
         CREATE TABLE pe (id int, d date) PARTITION BY RANGE ((d + 1));
         CREATE TABLE pe_1 PARTITION OF pe FOR VALUES FROM ('2000-01-01') TO ('2002-01-01');
         CREATE TABLE ph (id int, k int) PARTITION BY HASH (k);
         CREATE TABLE ph_0 PARTITION OF ph FOR VALUES WITH (MODULUS 1, REMAINDER 0);
         CREATE TABLE p2 (x int, y int, v int NOT NULL, PRIMARY KEY (x, y));
         CREATE TABLE c2f (id int PRIMARY KEY, x int, y int,
             FOREIGN KEY (x, y) REFERENCES p2 MATCH FULL);
         CREATE TABLE c2s (id int PRIMARY KEY, x int, y int, FOREIGN KEY (x, y) REFERENCES p2);",
    )
    .unwrap();
    db
}

/// Each output column's nullability (`true` = nullable).
#[track_caller]
fn assert_nullable(db: &PgCatalog, sql: &str, expected: &[(&str, bool)]) {
    let s = db.analyze(sql).unwrap();
    let actual: Vec<(&str, bool)> = s
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.nullable))
        .collect();
    assert_eq!(actual, expected, "nullability mismatch for `{sql}`");
}

#[track_caller]
fn nn(db: &PgCatalog, sql: &str) {
    let s = db.analyze(sql).unwrap();
    assert!(
        s.columns.iter().all(|c| !c.nullable),
        "expected NOT NULL for `{sql}`: {:?}",
        s.columns
    );
}

#[track_caller]
fn nullable(db: &PgCatalog, sql: &str) {
    let s = db.analyze(sql).unwrap();
    assert!(
        s.columns.iter().all(|c| c.nullable),
        "expected nullable for `{sql}`: {:?}",
        s.columns
    );
}

// ── Constraint shapes ────────────────────────────────────────────────────────

#[test]
fn a_boolean_equality_between_conditions_is_an_iff_or_a_xor() {
    let db = setup();
    nn(&db, "SELECT a_id FROM c1 WHERE kind = 'a'");
    nn(&db, "SELECT done_at FROM c5 WHERE status = 'a'");
    nn(&db, "SELECT b_id FROM c11 WHERE a_id IS NULL");
    nn(
        &db,
        "SELECT deleted_by FROM p9 WHERE deleted_at IS NOT NULL",
    );
    // A strict comparison proves its column non-NULL.
    nn(&db, "SELECT deleted_by FROM p9 WHERE deleted_at < 2");
    // The other side of the iff: the column is NULL, not unknown.
    nullable(&db, "SELECT a_id FROM c1 WHERE kind = 'b'");
    nullable(&db, "SELECT a_id FROM c1");
    nullable(&db, "SELECT b_id FROM c11 WHERE a_id IS NOT NULL");
    nullable(&db, "SELECT b_id FROM c11");
}

#[test]
fn not_is_distinct_from_case_and_coalesce_in_a_constraint_are_read() {
    let db = setup();
    nn(&db, "SELECT a_id FROM c9 WHERE kind = 'a'");
    nn(&db, "SELECT a_id FROM c3 WHERE kind = 'a'");
    nn(&db, "SELECT a_id FROM c2 WHERE kind = 'a'");
    nn(&db, "SELECT coalesce(a, b) AS c FROM p3");
    nullable(&db, "SELECT a_id FROM c9 WHERE kind = 'b'");
    nullable(&db, "SELECT a_id FROM c3 WHERE kind = 'b'");
    nullable(&db, "SELECT a_id FROM c2 WHERE kind = 'b'");
    nullable(&db, "SELECT a FROM p3");
}

#[test]
fn an_ordering_refutes_an_ordering_alternative() {
    let db = setup();
    nn(&db, "SELECT a_id FROM c4 WHERE lvl >= 2");
    nn(&db, "SELECT a_id FROM c4 WHERE lvl = 2");
    nn(&db, "SELECT a_id FROM c4 WHERE 2 <= lvl");
    nn(&db, "SELECT a_id FROM c4 WHERE lvl BETWEEN 2 AND 5");
    nn(&db, "SELECT a FROM par WHERE id >= 0");
    nn(&db, "SELECT a FROM par WHERE id > -1");
    // Ranges that overlap the alternative.
    nullable(&db, "SELECT a_id FROM c4 WHERE lvl >= 1");
    nullable(&db, "SELECT a_id FROM c4 WHERE lvl > 0");
    nullable(&db, "SELECT a_id FROM c4 WHERE lvl <= 2");
    nullable(&db, "SELECT a FROM par WHERE id > -2");
}

// ── Query facts ──────────────────────────────────────────────────────────────

#[test]
fn inequalities_in_lists_and_any_arrays_refute_alternatives() {
    let db = setup();
    nn(&db, "SELECT a_id FROM c10 WHERE kind <> 'b'");
    nn(&db, "SELECT a_id FROM c12 WHERE kind IN ('a', 'b')");
    nn(&db, "SELECT a_id FROM c6 WHERE kind IN ('a')");
    nn(&db, "SELECT a_id FROM c6 WHERE kind = ANY ('{a}')");
    nn(&db, "SELECT a_id FROM c6 WHERE kind = ANY (ARRAY['a'])");
    nn(&db, "SELECT a_id FROM c6 WHERE kind = 'a' OR kind = 'a'");
    nn(&db, "SELECT a_id FROM c12 WHERE kind = 'a' OR kind = 'b'");
    nn(
        &db,
        "SELECT CASE kind WHEN 'a' THEN a_id ELSE 0 END AS v FROM c6",
    );
    // A value outside the list, or a list too wide.
    nullable(&db, "SELECT a_id FROM c12 WHERE kind IN ('a', 'c')");
    nullable(&db, "SELECT a_id FROM c6 WHERE kind IN ('a', 'b')");
    nullable(&db, "SELECT a_id FROM c6 WHERE kind = ANY ('{a,b}')");
    nullable(&db, "SELECT a_id FROM c10 WHERE kind <> 'a'");
    nullable(
        &db,
        "SELECT CASE kind WHEN 'b' THEN a_id ELSE 0 END AS v FROM c6",
    );
    // A NULL in the list keeps IN from being FALSE in the constraint.
    nullable(&db, "SELECT a_id FROM cn WHERE kind = 'b'");
}

#[test]
fn a_nullable_column_or_a_collated_literal_proves_nothing() {
    let db = setup();
    nn(&db, "SELECT a_id FROM nk WHERE kind = 'a'");
    nn(
        &db,
        "SELECT a_id FROM nk WHERE kind IN ('a', 'b') AND kind <> 'b'",
    );
    // Past `kind <> 'a'` not TRUE, `kind` is `'a'` — or NULL, which
    // passes the CHECK too.
    nn(
        &db,
        "SELECT CASE WHEN kind <> 'a' THEN 0 ELSE a_id END AS v FROM c6",
    );
    nullable(
        &db,
        "SELECT CASE WHEN kind <> 'a' THEN 0 ELSE a_id END AS v FROM nk",
    );
    nn(&db, "SELECT a_id FROM ci WHERE kind = 'a'");
    // Another collation's equality says nothing of the column's.
    nullable(
        &db,
        "SELECT a_id FROM ci WHERE kind = 'a' COLLATE \"POSIX\"",
    );
    // `'today'` is read when the constraint is created, and again when
    // the query is: the same text, not the same value.
    nullable(&db, "SELECT x FROM dt WHERE d = 'today'");
    nullable(&db, "SELECT x FROM dt WHERE d IN ('today', 'tomorrow')");
}

#[test]
fn constraints_combine_and_split_into_cases() {
    let db = setup();
    nn(
        &db,
        "SELECT CASE WHEN kind = 'a' THEN a_id ELSE b_id END AS r FROM p5",
    );
    nn(&db, "SELECT coalesce(a_id, b_id) AS r FROM p5");
    nn(&db, "SELECT a_id FROM c14");
    nullable(&db, "SELECT a_id FROM p5");
    nullable(&db, "SELECT coalesce(a_id, 0 + NULL) AS r FROM p5");
    nullable(
        &db,
        "SELECT CASE WHEN kind = 'b' THEN a_id ELSE b_id END AS r FROM p5",
    );
}

// ── CASE without ELSE ────────────────────────────────────────────────────────

#[test]
fn a_case_whose_whens_cover_every_case_never_reaches_its_else() {
    let db = setup();
    nn(
        &db,
        "SELECT CASE s WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS r FROM p7",
    );
    nn(
        &db,
        "SELECT CASE WHEN s = 'a' THEN 1 WHEN s = 'b' THEN 2 END AS r FROM p7",
    );
    nn(
        &db,
        "SELECT CASE WHEN active THEN 1 WHEN NOT active THEN 2 END AS r FROM p8",
    );
    nn(
        &db,
        "SELECT CASE kind WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS r FROM p5",
    );
    nn(
        &db,
        "SELECT CASE WHEN kind = 'a' THEN 1 WHEN kind = 'b' THEN 2 END AS r FROM p5",
    );
    nn(
        &db,
        "SELECT CASE WHEN b IS NULL THEN 1 WHEN b IS NOT NULL THEN 2 END AS r FROM t",
    );
    nn(
        &db,
        "SELECT CASE WHEN b IS NOT NULL THEN b WHEN b IS NULL THEN 0 END AS r FROM t",
    );
    nn(
        &db,
        "SELECT CASE WHEN flag THEN 'a' WHEN NOT flag THEN 'b' END AS r FROM t",
    );
    nn(
        &db,
        "SELECT CASE WHEN a > 0 THEN 1 WHEN a <= 0 THEN 2 END AS r FROM t",
    );
    nn(
        &db,
        "SELECT CASE WHEN a > 0 THEN 'pos' END AS r FROM t WHERE a > 0",
    );
    // A value no WHEN covers: a NULL column, a missing label or value.
    nullable(
        &db,
        "SELECT CASE s WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS r FROM p7n",
    );
    nullable(&db, "SELECT CASE s WHEN 'a' THEN 1 END AS r FROM p7");
    nullable(&db, "SELECT CASE kind WHEN 'a' THEN 1 END AS r FROM p5");
    nullable(
        &db,
        "SELECT CASE WHEN a > 0 THEN 1 WHEN a < 0 THEN 2 END AS r FROM t",
    );
    nullable(
        &db,
        "SELECT CASE WHEN b > 0 THEN 1 WHEN b <= 0 THEN 2 END AS r FROM t",
    );
    nullable(
        &db,
        "SELECT CASE WHEN a > 0 THEN 'pos' END AS r FROM t WHERE a >= 0",
    );
    // A NULL-extended row breaks no constraint and holds no label.
    nullable(
        &db,
        "SELECT CASE p7.s WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS r \
         FROM t LEFT JOIN p7 ON p7.id = t.id",
    );
    nullable(
        &db,
        "SELECT CASE kind WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS r \
         FROM t LEFT JOIN p5 ON p5.id = t.id",
    );
    // A grouping set nulls the column out.
    nullable(
        &db,
        "SELECT CASE s WHEN 'a' THEN 1 WHEN 'b' THEN 2 END AS r FROM p7 GROUP BY ROLLUP (s)",
    );
    // An unreachable ELSE doesn't count, whatever it is.
    nn(
        &db,
        "SELECT CASE WHEN flag THEN 1 WHEN NOT flag THEN 2 ELSE b END AS r FROM t",
    );
}

// ── DML ──────────────────────────────────────────────────────────────────────

#[test]
fn what_where_says_of_a_column_an_update_sets_is_not_kept() {
    let db = setup();
    // RETURNING reads the new row: `kind` is `'b'` there.
    nullable(
        &db,
        "UPDATE c6 SET kind = 'b' WHERE kind = 'a' RETURNING a_id",
    );
    nullable(
        &db,
        "UPDATE c6 SET kind = 'b' WHERE kind IN ('a') RETURNING a_id",
    );
    nullable(&db, "UPDATE c4 SET lvl = 1 WHERE lvl >= 2 RETURNING a_id");
    nullable(
        &db,
        "UPDATE p8 SET active = false WHERE active RETURNING CASE WHEN active THEN 1 END AS r",
    );
    nn(
        &db,
        "UPDATE p8 SET x = 1 WHERE active RETURNING CASE WHEN active THEN 1 END AS r",
    );
}

// ── Partitions ───────────────────────────────────────────────────────────────

#[test]
fn a_partition_bound_keeps_its_key_non_null() {
    let db = setup();
    nn(&db, "SELECT d FROM pr");
    nn(&db, "SELECT d FROM pr_2000");
    nn(&db, "SELECT kind FROM pl_a");
    nn(&db, "SELECT kind FROM pl_b");
    nn(&db, "SELECT a, b FROM pr2");
    nn(&db, "SELECT a, b FROM pr2_1");
    nn(&db, "SELECT v FROM pl2_a");
    nn(&db, "SELECT d FROM pe_1");
    // A NULL partition, a default one, a hash one hold NULL keys.
    nullable(&db, "SELECT kind FROM pl");
    nullable(&db, "SELECT kind FROM pl_n");
    nullable(&db, "SELECT kind FROM pl2");
    nullable(&db, "SELECT kind FROM pl2_d");
    nullable(&db, "SELECT v FROM pl2_d");
    nullable(&db, "SELECT k FROM ph");
    nullable(&db, "SELECT k FROM ph_0");
    nullable(&db, "SELECT v FROM pr");
}

// ── MATCH FULL ───────────────────────────────────────────────────────────────

#[test]
fn a_match_full_foreign_key_has_all_or_none_of_its_columns() {
    let db = setup();
    assert_nullable(
        &db,
        "SELECT p2.v FROM c2f LEFT JOIN p2 ON p2.x = c2f.x AND p2.y = c2f.y \
         WHERE c2f.x IS NOT NULL",
        &[("v", false)],
    );
    nn(&db, "SELECT y FROM c2f WHERE x IS NOT NULL");
    nn(&db, "SELECT y FROM c2f WHERE x > 0");
    nullable(&db, "SELECT y FROM c2f");
    // MATCH SIMPLE allows a mix.
    nullable(&db, "SELECT y FROM c2s WHERE x IS NOT NULL");
    assert_nullable(
        &db,
        "SELECT p2.v FROM c2s LEFT JOIN p2 ON p2.x = c2s.x AND p2.y = c2s.y \
         WHERE c2s.x IS NOT NULL",
        &[("v", true)],
    );
}

#[test]
fn a_foreign_tables_checks_are_trusted_on_reads_only() {
    // PG enforces no CHECK on a foreign table, but its planner assumes
    // they hold (CREATE FOREIGN TABLE: "the system assumes them to hold
    // for purposes of query optimization"), and so does the analyzer when
    // the table is read. A write is not checked: a NULL is accepted.
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE EXTENSION postgres_fdw;
         CREATE SERVER nowhere FOREIGN DATA WRAPPER postgres_fdw;
         CREATE FOREIGN TABLE f (a int CHECK (a IS NOT NULL), b int,
             kind text, x int, CHECK (kind <> 'x' OR x IS NOT NULL)) SERVER nowhere;",
    )
    .unwrap();
    // Its rows are on a server the oracle can't reach.
    db.skip_pg_sanity();
    assert_nullable(&db, "SELECT a, b FROM f", &[("a", false), ("b", true)]);
    assert_nullable(&db, "SELECT x FROM f WHERE kind = 'x'", &[("x", false)]);
    // An alias list renames the columns the CHECKs name.
    nullable(&db, "SELECT a FROM f AS g(a2, a)");
    db.analyze("INSERT INTO f (a) VALUES (NULL)").unwrap();
}

/// A database with `postgres_fdw` and a server `s` nobody reaches, then
/// `sql`; the oracle can't read a foreign partition's rows.
fn with_foreign_server(sql: &str) -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE EXTENSION postgres_fdw;
         CREATE SERVER s FOREIGN DATA WRAPPER postgres_fdw;",
    )
    .unwrap();
    db.apply_sql(sql).unwrap();
    db.skip_pg_sanity();
    db
}

#[test]
fn a_foreign_partitions_bound_says_nothing_of_its_rows() {
    // PG checks a partition's bound on the rows written through the local
    // table, never on the rows a foreign server returns: the bound only
    // prunes, so a foreign partition may return any key, NULL included.
    for attach in [
        // A range bound, attached afterwards.
        "CREATE FOREIGN TABLE ft (k int, v text) SERVER s;
         CREATE TABLE p (k int, v text) PARTITION BY RANGE (k);
         ALTER TABLE p ATTACH PARTITION ft FOR VALUES FROM (0) TO (10);",
        // A range bound, created as a partition.
        "CREATE TABLE p (k int, v text) PARTITION BY RANGE (k);
         CREATE FOREIGN TABLE ft PARTITION OF p FOR VALUES FROM (0) TO (10) SERVER s;",
    ] {
        let db = with_foreign_server(attach);
        nullable(&db, "SELECT k FROM p");
        nullable(&db, "SELECT k FROM ft");
    }

    // A list bound, beside a local partition.
    let list = "CREATE TABLE p (k int, v text) PARTITION BY LIST (k);
         CREATE FOREIGN TABLE ft PARTITION OF p FOR VALUES IN (1, 2) SERVER s;
         CREATE TABLE p3 PARTITION OF p FOR VALUES IN (3);";
    let db = with_foreign_server(list);
    nullable(&db, "SELECT k FROM p");
    nullable(&db, "SELECT k FROM ft");
    nn(&db, "SELECT k FROM p3");
    // What an UPDATE or a DELETE returns was read from the partitions. An
    // INSERT routes its row by a key checked here, but a foreign
    // partition returns the row the server stored: a remote BEFORE
    // trigger may have set its key to NULL.
    nullable(&db, "UPDATE p SET v = 'x' RETURNING k");
    nullable(&db, "DELETE FROM p RETURNING k");
    nullable(&db, "INSERT INTO p (k, v) VALUES ($1, 'x') RETURNING k");
    // Written to directly, the foreign table returns the server's row too;
    // a local partition checks its bound on the row it stores.
    nullable(&db, "INSERT INTO ft (k, v) VALUES (1, 'x') RETURNING k");
    nullable(&db, "UPDATE ft SET v = 'x' RETURNING k");
    nullable(&db, "DELETE FROM ft RETURNING k");
    nn(&db, "INSERT INTO p3 (k, v) VALUES (3, 'x') RETURNING k");

    // Detached, or never there: the local partitions' bounds hold again.
    let detached = with_foreign_server(&format!("{list} ALTER TABLE p DETACH PARTITION ft;"));
    nn(&detached, "SELECT k FROM p");
    nullable(&detached, "SELECT k FROM ft");
    let local = with_foreign_server(
        "CREATE TABLE p (k int, v text) PARTITION BY LIST (k);
         CREATE TABLE p3 PARTITION OF p FOR VALUES IN (3);",
    );
    nn(&local, "SELECT k FROM p");

    // Under a local sub-partitioned table: nothing above the foreign one
    // holds of its rows, and the sub-partition's bound in `p` no longer
    // holds of the sub-partition's rows; a local sibling keeps both.
    let db = with_foreign_server(
        "CREATE TABLE p (k int, v text) PARTITION BY RANGE (k);
         CREATE TABLE sub PARTITION OF p FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (k);
         CREATE FOREIGN TABLE ft PARTITION OF sub FOR VALUES FROM (0) TO (10) SERVER s;
         CREATE TABLE loc PARTITION OF sub FOR VALUES FROM (10) TO (100);",
    );
    nullable(&db, "SELECT k FROM p");
    nullable(&db, "SELECT k FROM sub");
    nullable(&db, "SELECT k FROM ft");
    nn(&db, "SELECT k FROM loc");
}

// ── CASE branches the facts refute ───────────────────────────────────────────

#[test]
fn a_case_branch_whose_when_is_refuted_is_never_the_result() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE k (id int PRIMARY KEY, kind text NOT NULL CHECK (kind IN ('a', 'b')),
             lvl int NOT NULL CHECK (lvl BETWEEN 1 AND 3), x int);
         CREATE TABLE kn (id int PRIMARY KEY, kind text NOT NULL);
         ALTER TABLE kn ADD CONSTRAINT kn_kind CHECK (kind IN ('a', 'b')) NOT VALID;
         CREATE TABLE ke (id int PRIMARY KEY, kind text NOT NULL,
             CONSTRAINT ke_kind CHECK (kind IN ('a', 'b')) NOT ENFORCED);
         CREATE TABLE o (id int PRIMARY KEY);",
    )
    .unwrap();
    // A WHEN no row the CHECK allows satisfies: its NULL never counts.
    nn(
        &db,
        "SELECT CASE WHEN kind = 'z' THEN NULL ELSE 'x' END AS r FROM k",
    );
    nn(
        &db,
        "SELECT CASE WHEN kind = 'a' THEN 'A' WHEN kind = 'b' THEN 'B' \
         WHEN kind = 'c' THEN NULL END AS r FROM k",
    );
    nn(
        &db,
        "SELECT CASE WHEN lvl > 5 THEN x ELSE 0 END AS r FROM k",
    );
    // Nor one the earlier WHENs not being TRUE refute: no kind is left
    // once both values are handled.
    nn(
        &db,
        "SELECT CASE WHEN kind = 'a' THEN 1 WHEN kind = 'b' THEN 2 \
         WHEN kind = 'a' THEN x ELSE 3 END AS r FROM k",
    );
    // Nor one the WHERE refutes.
    nn(
        &db,
        "SELECT CASE WHEN x > 10 THEN NULL ELSE 1 END AS r FROM k WHERE x < 5",
    );
    // The simple form compares the subject with each value.
    nn(
        &db,
        "SELECT CASE kind WHEN 'z' THEN NULL ELSE 'x' END AS r FROM k",
    );
    nn(
        &db,
        "SELECT CASE kind WHEN 'a' THEN 'A' WHEN 'b' THEN 'B' WHEN 'c' THEN NULL END AS r FROM k",
    );
    // A WHEN some row satisfies still counts.
    nullable(
        &db,
        "SELECT CASE WHEN kind = 'a' THEN NULL ELSE 'x' END AS r FROM k",
    );
    nullable(
        &db,
        "SELECT CASE kind WHEN 'b' THEN x ELSE 0 END AS r FROM k",
    );
    nullable(
        &db,
        "SELECT CASE WHEN lvl > 2 THEN x ELSE 0 END AS r FROM k",
    );
    // A NOT VALID constraint proves nothing of stored rows until it is
    // validated; a NOT ENFORCED one never does. After VALIDATE, types.
    nullable(
        &db,
        "SELECT CASE WHEN kind = 'z' THEN NULL ELSE 'x' END AS r FROM kn",
    );
    db.apply_sql("ALTER TABLE kn VALIDATE CONSTRAINT kn_kind;")
        .unwrap();
    nn(
        &db,
        "SELECT CASE WHEN kind = 'z' THEN NULL ELSE 'x' END AS r FROM kn",
    );
    nullable(
        &db,
        "SELECT CASE WHEN kind = 'z' THEN NULL ELSE 'x' END AS r FROM ke",
    );
    // A NULL-extended row makes `kind = 'z'` not TRUE (it reaches the
    // ELSE), and no row with a kind holds 'z'.
    nn(
        &db,
        "SELECT CASE WHEN k.kind = 'z' THEN NULL ELSE 'x' END AS r \
         FROM o LEFT JOIN k ON k.id = o.id",
    );
    nn(
        &db,
        "SELECT CASE k.kind WHEN 'z' THEN NULL ELSE 'x' END AS r \
         FROM o LEFT JOIN k ON k.id = o.id",
    );
    // … but it gets past every WHEN, so the implicit ELSE is reached; and
    // `kind = 'a'` can be TRUE.
    nullable(
        &db,
        "SELECT CASE WHEN k.kind = 'a' THEN 'A' WHEN k.kind = 'b' THEN 'B' \
         WHEN k.kind = 'z' THEN 'Z' END AS r FROM o LEFT JOIN k ON k.id = o.id",
    );
    nullable(
        &db,
        "SELECT CASE WHEN k.kind = 'a' THEN NULL ELSE 'x' END AS r \
         FROM o LEFT JOIN k ON k.id = o.id",
    );
    // A refuted branch is no part of the value set or range, though it
    // still takes part in the result type.
    let s = db
        .analyze(
            "SELECT CASE WHEN kind = 'a' THEN 'A' WHEN kind = 'b' THEN 'B' \
             WHEN kind = 'c' THEN 'C' END AS v, \
             CASE kind WHEN 'a' THEN 1 WHEN 'z' THEN 100 ELSE 2 END AS n, \
             CASE WHEN kind = 'z' THEN 1.5 ELSE 1 END AS t, \
             CASE WHEN kind = 'a' THEN 'A' WHEN kind = 'c' THEN 'C' ELSE 'B' END AS w \
             FROM k",
        )
        .unwrap();
    let values: Vec<Option<Vec<&str>>> = s
        .columns
        .iter()
        .map(|c| {
            c.refinement
                .values
                .as_ref()
                .map(|vs| vs.iter().map(String::as_str).collect())
        })
        .collect();
    assert_eq!(values[0], Some(vec!["A", "B"]));
    assert_eq!(values[1], Some(vec!["1", "2"]));
    assert_eq!(values[3], Some(vec!["A", "B"]));
    let range = s.columns[1].refinement.range.unwrap_or_default();
    assert_eq!((range.lo, range.hi), (Some(1), Some(2)));
    assert!(matches!(&s.columns[2].pg_type, Type::Basic { name, .. } if name == "numeric"));
    assert!(s.columns.iter().all(|c| !c.nullable));
}

/// A CHECK over a call tree bounds the expression's value without making
/// it NOT NULL: `char_length(message)` is NULL for a NULL message, and the
/// constraint says what it is otherwise.
#[test]
fn a_check_over_an_expression_keeps_it_nullable() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE v (
            id integer PRIMARY KEY,
            message text CHECK (message IS NULL OR char_length(message) BETWEEN 1 AND 72)
         );",
    )
    .unwrap();
    nullable(&db, "SELECT char_length(message) FROM v");
    nullable(&db, "SELECT char_length(message) AS n FROM v");
    // The query's own NOT NULL test does settle it.
    nn(
        &db,
        "SELECT char_length(message) FROM v WHERE char_length(message) IS NOT NULL",
    );
    // A constraint saying the expression is non-NULL is no fact a query
    // gets: it would be matched by the expression's text alone, whatever
    // routine a query's call resolves to.
    db.apply_sql(
        "CREATE TABLE w (
            id integer PRIMARY KEY,
            message text CHECK (char_length(message) IS NOT NULL)
         );",
    )
    .unwrap();
    nullable(&db, "SELECT char_length(message) FROM w");
}

// ── A qual's OR structure as knowledge of the row ────────────────────────────

fn qual_setup() -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE qt (id int PRIMARY KEY, x int CHECK (x > 0), a int, b int);
         CREATE TABLE qtn (id int PRIMARY KEY, x int NOT NULL CHECK (x > 0), a int, b int);
         CREATE TABLE qt0 (id int PRIMARY KEY, x int, a int, b int);
         CREATE TABLE qu (id int PRIMARY KEY, y int);",
    )
    .unwrap();
    db
}

/// `WHERE (x < 0 AND a IS NOT NULL) OR b IS NOT NULL` is read as the two
/// ways it can be TRUE: the CHECK refutes the first (`x > 0`), so `b` is
/// non-NULL. Without the CHECK, or with an arm the CHECK leaves possible,
/// nothing is.
#[test]
fn an_or_in_the_where_refutes_a_check_alternative() {
    let db = qual_setup();
    nn(
        &db,
        "SELECT b FROM qt WHERE (x < 0 AND a IS NOT NULL) OR b IS NOT NULL",
    );
    // `x > 5` overlaps the CHECK's `x > 0`: both ways stay possible.
    nullable(
        &db,
        "SELECT b FROM qt WHERE (x > 5 AND a IS NOT NULL) OR b IS NOT NULL",
    );
    // The constraint is what refutes the arm.
    nullable(
        &db,
        "SELECT b FROM qt0 WHERE (x < 0 AND a IS NOT NULL) OR b IS NOT NULL",
    );
    nullable(
        &db,
        "SELECT a FROM qt WHERE (x < 0 AND a IS NOT NULL) OR b IS NOT NULL",
    );
    // Read exactly: an arm that is TRUE says its comparisons are TRUE, so
    // they are non-NULL (`x > 5` left is the only way past the CHECK).
    let mut db = qual_setup();
    db.apply_sql("CREATE TABLE qt2 (id int PRIMARY KEY, x int, y int CHECK (y < 0), c int);")
        .unwrap();
    nn(
        &db,
        "SELECT x FROM qt2 WHERE (y > 0 AND c IS NOT NULL) OR x > 5",
    );
    nullable(
        &db,
        "SELECT x FROM qt2 WHERE (y < 0 AND c IS NOT NULL) OR x > 5",
    );
}

/// The same in an ON: an inner join's ON holds for every joined row, a
/// LEFT join's only where the nullable side's row is there — a null-extended
/// one keeps its columns NULL.
#[test]
fn an_or_in_an_on_refutes_a_check_alternative_when_the_row_is_there() {
    let db = qual_setup();
    nn(
        &db,
        "SELECT t.b FROM qu JOIN qt t ON (t.x < 0 AND t.a IS NOT NULL) OR t.b IS NOT NULL",
    );
    nullable(
        &db,
        "SELECT t.b FROM qu LEFT JOIN qt t ON (t.x < 0 AND t.a IS NOT NULL) OR t.b IS NOT NULL",
    );
    // An ON says nothing of the preserved side's rows: they stay without a
    // match. (The CHECK refutes the first arm, so the second one would prove
    // `t.a` non-NULL had the ON held of every row.)
    nullable(
        &db,
        "SELECT t.a FROM qt t LEFT JOIN qu u ON (t.x < 0 AND t.b IS NOT NULL) OR t.a IS NOT NULL",
    );
}

/// A view's rows are its base table's: the constraints read over the plain
/// columns it exposes hold of the view's row too.
#[test]
fn an_or_in_the_where_refutes_a_views_check() {
    let mut db = qual_setup();
    db.apply_sql("CREATE VIEW qv AS SELECT id, x, a, b FROM qt;")
        .unwrap();
    nn(
        &db,
        "SELECT b FROM qv WHERE (x < 0 AND a IS NOT NULL) OR b IS NOT NULL",
    );
    // An alias list renames the columns the CHECK constraints are written
    // over: nothing is known of them.
    nullable(
        &db,
        "SELECT s FROM qt AS z(i, q, r, s) WHERE (q < 0 AND r IS NOT NULL) OR s IS NOT NULL",
    );
}

/// A conjunct about a JSON expression the constraints already speak of is
/// read as that expression is: no column of the entry is proved through it,
/// and the clause is kept with the constraints' own — not weakened.
#[test]
fn an_or_over_a_json_expression_proves_no_column() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE jt (id int PRIMARY KEY, payload jsonb,
             CHECK (jsonb_typeof(payload) = 'object'), b int);",
    )
    .unwrap();
    nullable(
        &db,
        "SELECT b FROM jt
         WHERE (jsonb_typeof(payload) = 'array' AND id > 0) OR b IS NOT NULL",
    );
}

/// A conjunct reading the columns of two entries is no one entry's clause:
/// nothing is refuted.
#[test]
fn an_or_over_two_entries_proves_nothing() {
    let db = qual_setup();
    nullable(
        &db,
        "SELECT t.b FROM qu u, qt t WHERE t.x < u.y OR t.b IS NOT NULL",
    );
    nullable(
        &db,
        "SELECT t.b FROM qu u, qt t WHERE (t.x < u.y AND t.a IS NOT NULL) OR t.b IS NOT NULL",
    );
}

/// A CASE's WHEN is read where its THEN is: `(x < 0 AND a IS NOT NULL) OR
/// b IS NOT NULL` being TRUE, the CHECK refutes the first arm, so `b` is
/// non-NULL in the THEN. A missing ELSE is the CASE's NULL, so the result
/// stays nullable there.
#[test]
fn an_or_in_a_case_when_refutes_a_check_alternative() {
    let db = qual_setup();
    nn(
        &db,
        "SELECT CASE WHEN (x < 0 AND a IS NOT NULL) OR b IS NOT NULL THEN b ELSE 0 END FROM qt",
    );
    nullable(
        &db,
        "SELECT CASE WHEN (x < 0 AND a IS NOT NULL) OR b IS NOT NULL THEN b END FROM qt",
    );
    // No CHECK refutes the arm: `b` may be NULL in the THEN.
    nullable(
        &db,
        "SELECT CASE WHEN (x < 0 AND a IS NOT NULL) OR b IS NOT NULL THEN b ELSE 0 END FROM qt0",
    );
}

/// A WHEN taken is TRUE, the ones before it not TRUE: their whole condition
/// read negatively — `b IS NULL AND x > 0` not TRUE means `b` is non-NULL,
/// or `x` isn't `> 0` (NULL or `<= 0`, which the CHECK refutes) — so the
/// ELSE's `b` is non-NULL.
#[test]
fn a_case_else_after_a_when_not_taken_refutes_a_check_alternative() {
    let db = qual_setup();
    nn(
        &db,
        "SELECT CASE WHEN b IS NULL AND x > 0 THEN 0 ELSE b END FROM qtn",
    );
    // The CHECK alone leaves `x` NULL, where the WHEN is not TRUE.
    nullable(
        &db,
        "SELECT CASE WHEN b IS NULL AND x > 0 THEN 0 ELSE b END FROM qt",
    );
    // Without the CHECK, `x > 0` not TRUE is possible: `b` may be NULL.
    nullable(
        &db,
        "SELECT CASE WHEN b IS NULL AND x > 0 THEN 0 ELSE b END FROM qt0",
    );
}

/// A HAVING is read where its columns are: its OR's `x < 0` arm is refuted
/// by the CHECK, so the other says `b` is non-NULL.
#[test]
fn an_or_in_a_having_refutes_a_check_alternative() {
    let db = qual_setup();
    nn(
        &db,
        "SELECT b FROM qt GROUP BY b, x HAVING (x < 0) OR b IS NOT NULL",
    );
    // The constraint is what refutes the arm.
    nullable(
        &db,
        "SELECT b FROM qt0 GROUP BY b, x HAVING (x < 0) OR b IS NOT NULL",
    );
}

/// Under grouping sets, a column some set nulls out is read as NULL there:
/// the clause mentioning it says nothing of the row the CHECKs describe, so
/// it is dropped (`x` is omitted from `()`).
#[test]
fn grouping_sets_drop_a_having_clause() {
    let db = qual_setup();
    nullable(
        &db,
        "SELECT b FROM qtn GROUP BY GROUPING SETS ((b, x), ())
         HAVING (x < 0) OR b IS NOT NULL",
    );
    // The set holding both columns keeps the reasoning.
    nn(
        &db,
        "SELECT b FROM qtn GROUP BY GROUPING SETS ((b, x))
         HAVING (x < 0) OR b IS NOT NULL",
    );
}

/// An aggregate's value is not the row's: `max(x) < 0` says nothing of `x`,
/// so it is no clause the CHECKs reason with.
#[test]
fn an_aggregate_in_a_having_keeps_no_clause() {
    let db = qual_setup();
    nullable(
        &db,
        "SELECT b FROM qtn GROUP BY b, x HAVING max(x) < 0 OR b IS NOT NULL",
    );
}

// ── Joint clauses: a WHERE conjunct over several entries ─────────────────────

fn joint_setup() -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id int PRIMARY KEY, x int CHECK (x > 0));
         CREATE TABLE t0 (id int PRIMARY KEY, x int);
         CREATE TABLE u (id int PRIMARY KEY, b int);
         CREATE TABLE v (id int PRIMARY KEY, y int CHECK (y > 0), c int);
         CREATE TABLE w (id int PRIMARY KEY, z int);",
    )
    .unwrap();
    db
}

/// A WHERE conjunct reading two entries is read over both at once, each
/// column named by its entry: `t.x < 0` is refuted by `t`'s CHECK, leaving
/// `u.b IS NOT NULL` as the only way the WHERE is true.
#[test]
fn a_joint_clause_lets_one_checks_refute_anothers_alternative() {
    let db = joint_setup();
    nn(
        &db,
        "SELECT u.b FROM t JOIN u ON t.id = u.id WHERE t.x < 0 OR u.b IS NOT NULL",
    );
    // Without the CHECK the first arm stays possible.
    nullable(
        &db,
        "SELECT u.b FROM t0 JOIN u ON t0.id = u.id WHERE t0.x < 0 OR u.b IS NOT NULL",
    );
    // `x < 5` overlaps the CHECK's `x > 0`: both arms stay possible.
    nullable(
        &db,
        "SELECT u.b FROM t JOIN u ON t.id = u.id WHERE t.x < 5 OR u.b IS NOT NULL",
    );
}

/// Only an entry that is always there breaks its constraints: a LEFT join's
/// NULL-extended side contributes none. Preserved, `t`'s CHECK refutes the
/// first arm; NULL-extended, it does not — and the analyzer doesn't know
/// `t.x` is NULL for those rows (only that it may be), so the arm stays
/// possible and `u.b` is left nullable. Sound, if weaker than the truth.
#[test]
fn a_left_joins_null_extended_entry_keeps_no_constraints() {
    let db = joint_setup();
    nn(
        &db,
        "SELECT u.b FROM t LEFT JOIN u ON t.id = u.id WHERE t.x < 0 OR u.b IS NOT NULL",
    );
    nullable(
        &db,
        "SELECT u.b FROM u LEFT JOIN t ON t.id = u.id WHERE t.x < 0 OR u.b IS NOT NULL",
    );
}

/// Two joint clauses sharing `v` link all three entries; an entry with no
/// constraints of its own (`w`) still has its columns proven by them.
#[test]
fn joint_clauses_chain_through_a_shared_entry() {
    let db = joint_setup();
    nn(
        &db,
        "SELECT w.z FROM t JOIN v ON t.id = v.id JOIN w ON v.id = w.id \
         WHERE (t.x < 0 OR v.c IS NOT NULL) AND (v.y < 0 OR w.z IS NOT NULL)",
    );
    // `w` has no CHECK constraints: the clause alone proves its column.
    nn(
        &db,
        "SELECT w.z FROM t JOIN w ON t.id = w.id WHERE t.x < 0 OR w.z IS NOT NULL",
    );
    // An entry that does have them keeps its column as well.
    nn(
        &db,
        "SELECT v.c FROM t JOIN v ON t.id = v.id WHERE t.x < 0 OR v.c IS NOT NULL",
    );
}

/// Joint clauses are knowledge of the WHERE alone: an ON, a HAVING and a
/// WHEN read them (they hold where the condition is TRUE) but keep them
/// nowhere ([`Facts::joint_clauses`]).
#[test]
fn a_joint_clause_outside_the_where_proves_nothing() {
    let db = joint_setup();
    nullable(
        &db,
        "SELECT u.b FROM t JOIN u ON t.id = u.id AND (t.x < 0 OR u.b IS NOT NULL)",
    );
    nullable(
        &db,
        "SELECT u.b FROM t JOIN u ON t.id = u.id GROUP BY u.b, t.x \
         HAVING t.x < 0 OR u.b IS NOT NULL",
    );
    nullable(
        &db,
        "SELECT CASE WHEN t.x < 0 OR u.b IS NOT NULL THEN u.b ELSE 0 END \
         FROM t JOIN u ON t.id = u.id",
    );
}

/// A CHECK re-created as the old expression OR one more disjunct, or with
/// an `IN` list extended, is implied by the old CHECKs: the arms in which
/// the new one is FALSE (all of its disjuncts FALSE at once, read exactly)
/// are mostly arms no row satisfies (`a IS NULL AND a IS NOT NULL`), and
/// the rest the old constraint refutes. A conjunct added to it, or a
/// shrunk list, is not implied.
#[test]
fn a_check_widened_by_a_disjunct_is_implied_by_the_old_one() {
    // Whether each conjunct of `items`'s CHECKs over `kind` in the new
    // catalog is implied by the old one's.
    let implied = |old_sql: &str, migration: &str| -> Vec<bool> {
        let mut old = PgCatalog::new().unwrap();
        old.apply_sql(old_sql).unwrap();
        let mut new = PgCatalog::new().unwrap();
        new.apply_sql(old_sql).unwrap();
        new.apply_sql(migration).unwrap();
        let relid = new.resolve_table(None, "items").unwrap().oid;
        let old_relid = old.resolve_table(None, "items").unwrap().oid;
        new.column_write_constraints(relid, "kind")
            .iter()
            .flat_map(|c| &c.parts)
            .map(|p| new.check_part_implied_by(relid, &p.key, &old, old_relid))
            .collect()
    };
    const OLD: &str = "CREATE TABLE items (a int, b int, kind text,
        CONSTRAINT items_about_one_thing CHECK ((a IS NULL) <> (b IS NULL)
            OR (a IS NULL AND b IS NULL AND kind IN ('x', 'y'))));";
    let replace = |check: &str| {
        format!(
            "ALTER TABLE items DROP CONSTRAINT items_about_one_thing;
             ALTER TABLE items ADD CONSTRAINT items_about_one_thing CHECK ({check});"
        )
    };
    // The old expression plus one more disjunct.
    assert_eq!(
        implied(
            OLD,
            &replace(
                "((a IS NULL) <> (b IS NULL)
                 OR (a IS NULL AND b IS NULL AND kind IN ('x', 'y')))
                 OR (a IS NULL AND b IS NULL AND kind = 'z')"
            )
        ),
        [true]
    );
    // The `IN` list inside it extended.
    assert_eq!(
        implied(
            OLD,
            &replace(
                "(a IS NULL) <> (b IS NULL)
                 OR (a IS NULL AND b IS NULL AND kind IN ('x', 'y', 'z'))"
            )
        ),
        [true]
    );
    // The extra disjunct conjoined instead: that conjunct is not implied
    // (the old expression itself, re-created as it was, is).
    assert_eq!(
        implied(
            OLD,
            &replace(
                "((a IS NULL) <> (b IS NULL)
                 OR (a IS NULL AND b IS NULL AND kind IN ('x', 'y')))
                 AND kind <> 'x'"
            )
        ),
        [true, false]
    );
    // The `IN` list shrunk.
    assert_eq!(
        implied(
            OLD,
            &replace(
                "(a IS NULL) <> (b IS NULL)
                 OR (a IS NULL AND b IS NULL AND kind IN ('x'))"
            )
        ),
        [false]
    );
    // A bare `IN` list extended, and shrunk.
    const LIST: &str = "CREATE TABLE items (kind text,
        CONSTRAINT items_kind CHECK (kind IN ('x', 'y')));";
    let replace_list = |check: &str| {
        format!(
            "ALTER TABLE items DROP CONSTRAINT items_kind;
             ALTER TABLE items ADD CONSTRAINT items_kind CHECK ({check});"
        )
    };
    assert_eq!(
        implied(LIST, &replace_list("kind IN ('x', 'y', 'z')")),
        [true]
    );
    assert_eq!(implied(LIST, &replace_list("kind IN ('x')")), [false]);
}

/// The refuted arm leaves the other's comparison as the only way the WHERE
/// is true, so `u.b`'s value is known and a select-list comparison of it is
/// decided (what the lint's `constant_condition` reports).
#[test]
fn a_joint_clause_decides_a_select_list_comparison() {
    let db = joint_setup();
    let s = db
        .analyze(
            "SELECT u.b = 5 AS c FROM t JOIN u ON t.id = u.id \
             WHERE t.x < 0 OR u.b = 5",
        )
        .unwrap();
    let values: Option<Vec<&str>> = s.columns[0]
        .refinement
        .values
        .as_ref()
        .map(|vs| vs.iter().map(String::as_str).collect());
    assert_eq!(values, Some(vec!["true"]));
}
