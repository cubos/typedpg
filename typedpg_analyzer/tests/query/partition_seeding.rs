//! The nullability oracle's seeding of partitioned tables (`pg_sanity`'s
//! `seed.sql`): a RANGE or LIST partitioned table gets its rows through
//! its partitions, each with keys its bound takes, so the queries over it
//! run over rows; a relation left empty (a foreign table) is counted, and
//! fails the check under `PG_SANITY_STRICT_SEED=1`.

use crate::common::*;
use typedpg_analyzer::{DivergenceKind, SoundnessStats};

fn catalog(sql: &str) -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(sql).unwrap();
    db
}

fn stats(db: &PgCatalog) -> SoundnessStats {
    db.pg_sanity_soundness_stats()
        .expect("the catalog has a live mirror")
}

/// Whether the seeder ran an INSERT into `rel` starting its values with
/// `values` (the key's expression).
#[track_caller]
fn seeded(stats: &SoundnessStats, rel: &str, values: &str) -> bool {
    let prefix = format!("INSERT INTO {rel} ");
    stats
        .seeded
        .iter()
        .any(|i| i.starts_with(&prefix) && i.contains(&format!("VALUES ({values}")))
}

/// The analysis of `sql` with column `col` forged NOT NULL, run through
/// the mirror: the nullability oracle's divergence.
#[track_caller]
fn forged_not_null(db: &PgCatalog, sql: &str, col: usize) -> Option<typedpg_analyzer::Divergence> {
    let mut analysis = db.analyze(sql).unwrap();
    assert!(analysis.columns[col].nullable, "{sql}: column {col}");
    analysis.columns[col].nullable = false;
    db.pg_sanity_check_analysis(sql, &analysis)
}

const CASE_A: &str = "
    CREATE TABLE ev (id int NOT NULL, at date NOT NULL, note text) PARTITION BY RANGE (at);
    CREATE TABLE ev_2031 PARTITION OF ev FOR VALUES FROM ('2031-03-01') TO ('2031-04-01');
    CREATE TABLE lst (k text, v int) PARTITION BY LIST (k);
    CREATE TABLE lst_ab PARTITION OF lst FOR VALUES IN ('a-very-specific-value');
    CREATE TABLE h (k int, v int) PARTITION BY HASH (k);
    CREATE TABLE h0 PARTITION OF h FOR VALUES WITH (MODULUS 2, REMAINDER 0);
    CREATE TABLE h1 PARTITION OF h FOR VALUES WITH (MODULUS 2, REMAINDER 1);";

#[test]
fn range_and_list_partitions_get_rows_within_their_bounds() {
    // Case A: through the parents, no sample value falls in these bounds.
    let db = catalog(CASE_A);
    let lst = db.analyze("SELECT k, coalesce(v,0) AS v FROM lst").unwrap();
    assert!(!lst.columns[0].nullable && !lst.columns[1].nullable);
    let ev = db.analyze("SELECT note, at FROM ev").unwrap();
    assert!(ev.columns[0].nullable && !ev.columns[1].nullable);
    let h = db.analyze("SELECT k, 1 AS one FROM h").unwrap();
    assert!(h.columns[0].nullable);

    let stats = stats(&db);
    assert_eq!(stats.checked, 3, "{stats:#?}");
    assert!(stats.seed_skips.is_empty(), "{stats:#?}");
    assert!(
        seeded(
            &stats,
            "public.ev_2031",
            "('1')::integer, ('2031-03-01')::date"
        ),
        "{stats:#?}"
    );
    assert!(
        seeded(&stats, "public.lst_ab", "('a-very-specific-value')::text"),
        "{stats:#?}"
    );
    assert_eq!(stats.read_unseeded, 0, "{stats:#?}");
    assert_eq!(stats.never_executed, 0, "{stats:#?}");
}

#[test]
fn hash_partitioned_tables_are_seeded_through_the_parent_as_before() {
    // Case B: the NULL key goes in, and the oracle sees it.
    let db = catalog(CASE_A);
    let sql = "SELECT k, 1 AS one FROM h";
    let divergence = forged_not_null(&db, sql, 0).expect("the oracle sees the NULL key");
    assert_eq!(divergence.kind, DivergenceKind::Nullability);
    assert!(divergence.message.contains("column 0 'k'"), "{divergence}");
    let stats = stats(&db);
    assert!(seeded(&stats, "public.h", "NULL, NULL)"), "{stats:#?}");
    assert!(seeded(&stats, "public.h", "('2')::integer"), "{stats:#?}");
    assert!(
        !stats
            .seeded
            .iter()
            .any(|i| i.starts_with("INSERT INTO public.h0")
                || i.starts_with("INSERT INTO public.h1")),
        "{stats:#?}"
    );
    assert!(stats.seed_skips.is_empty(), "{stats:#?}");
}

#[test]
fn a_list_partition_listing_null_gets_the_null_key() {
    // Case D1.
    let db = catalog(
        "CREATE TABLE l (k text, v int) PARTITION BY LIST (k);
         CREATE TABLE l_x PARTITION OF l FOR VALUES IN ('x', NULL);",
    );
    let q = db.analyze("SELECT k, 1 AS one FROM l").unwrap();
    assert!(q.columns[0].nullable);
    let stats = stats(&db);
    assert!(seeded(&stats, "public.l_x", "NULL::text"), "{stats:#?}");
    assert!(seeded(&stats, "public.l_x", "('x')::text"), "{stats:#?}");
    assert!(stats.seed_skips.is_empty(), "{stats:#?}");
    assert_eq!(stats.read_unseeded, 0, "{stats:#?}");
}

#[test]
fn a_default_partition_gets_the_null_key_and_one_outside_the_others() {
    // Case D2.
    let db = catalog(
        "CREATE TABLE r (k int, v text) PARTITION BY RANGE (k);
         CREATE TABLE r_0 PARTITION OF r FOR VALUES FROM (0) TO (10);
         CREATE TABLE r_def PARTITION OF r DEFAULT;",
    );
    let q = db.analyze("SELECT k, 1 AS one FROM r").unwrap();
    assert!(q.columns[0].nullable);
    let stats = stats(&db);
    assert!(seeded(&stats, "public.r_0", "(0)::integer"), "{stats:#?}");
    assert!(
        seeded(&stats, "public.r_def", "NULL::integer"),
        "{stats:#?}"
    );
    // 0 - 1: below r_0's range.
    assert!(
        seeded(&stats, "public.r_def", "(('0'::numeric - 1))::integer"),
        "{stats:#?}"
    );
    assert!(stats.seed_skips.is_empty(), "{stats:#?}");
    assert_eq!(stats.read_unseeded, 0, "{stats:#?}");
}

const CASE_D3: &str = "
    CREATE TABLE s (at date NOT NULL, reg text, note text) PARTITION BY RANGE (at);
    CREATE TABLE s_2031 PARTITION OF s FOR VALUES FROM ('2031-03-01') TO ('2031-04-01')
        PARTITION BY LIST (reg);
    CREATE TABLE s_2031_br PARTITION OF s_2031 FOR VALUES IN ('br');
    CREATE TABLE s_2031_def PARTITION OF s_2031 DEFAULT;";

#[test]
fn a_sub_partition_gets_the_keys_of_every_level() {
    // Case D3.
    let db = catalog(CASE_D3);
    let q = db.analyze("SELECT at, reg, note FROM s").unwrap();
    assert!(!q.columns[0].nullable && q.columns[1].nullable && q.columns[2].nullable);
    let stats = stats(&db);
    assert!(
        seeded(
            &stats,
            "public.s_2031_br",
            "('2031-03-01')::date, ('br')::text"
        ),
        "{stats:#?}"
    );
    assert!(
        seeded(
            &stats,
            "public.s_2031_def",
            "('2031-03-01')::date, NULL::text"
        ),
        "{stats:#?}"
    );
    assert!(
        seeded(
            &stats,
            "public.s_2031_def",
            "('2031-03-01')::date, ('')::text"
        ),
        "{stats:#?}"
    );
    assert!(stats.seed_skips.is_empty(), "{stats:#?}");
    assert_eq!(stats.read_unseeded, 0, "{stats:#?}");
}

#[test]
fn the_oracle_catches_a_not_null_wrongly_drawn_from_a_partition_bound() {
    // Case E: `reg` is NULL in the DEFAULT sub-partition. With `s` left
    // empty, the forged claim went unseen.
    let db = catalog(CASE_D3);
    let divergence = forged_not_null(&db, "SELECT at, reg, note FROM s", 1)
        .expect("the oracle sees the NULL reg");
    assert_eq!(divergence.kind, DivergenceKind::Nullability);
    assert!(
        divergence.message.contains("column 1 'reg'"),
        "{divergence}"
    );
}

const CASE_C: &str = "
    CREATE EXTENSION postgres_fdw;
    CREATE SERVER local FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'localhost', dbname 'postgres');
    CREATE USER MAPPING FOR postgres SERVER local OPTIONS (user 'postgres');
    CREATE FOREIGN TABLE ft (k int, v text) SERVER local OPTIONS (table_name 'remote_t');
    CREATE TABLE p (k int, v text) PARTITION BY RANGE (k);
    ALTER TABLE p ATTACH PARTITION ft FOR VALUES FROM (0) TO (10);";

const CASE_C_QUERY: &str = "SELECT k, 1 AS one FROM p";

#[test]
fn a_foreign_partition_is_not_seedable_and_its_queries_are_counted() {
    // Case C, PG_SANITY_STRICT_SEED unset: counted, not failed.
    let db = catalog(CASE_C);
    db.analyze(CASE_C_QUERY).unwrap();
    let stats = stats(&db);
    assert_eq!(stats.checked, 1, "{stats:#?}");
    assert_eq!(stats.executions, 0, "{stats:#?}");
    assert_eq!(stats.never_executed, 1, "{stats:#?}");
    assert_eq!(stats.read_unseeded, 1, "{stats:#?}");
    assert_eq!(
        stats.seed_skips,
        ["public.ft: foreign table: not seedable"],
        "{stats:#?}"
    );
}

#[test]
fn a_standalone_foreign_table_is_not_seedable() {
    let db = catalog(
        "CREATE EXTENSION postgres_fdw;
         CREATE SERVER local FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'localhost', dbname 'postgres');
         CREATE USER MAPPING FOR postgres SERVER local OPTIONS (user 'postgres');
         CREATE FOREIGN TABLE ft (k int, v text) SERVER local OPTIONS (table_name 'remote_t');
         CREATE TABLE t (k int);",
    );
    db.analyze("SELECT k, 1 AS one FROM ft").unwrap();
    db.analyze("SELECT k, 1 AS one FROM t").unwrap();
    let stats = stats(&db);
    assert_eq!(stats.checked, 2, "{stats:#?}");
    assert_eq!(stats.read_unseeded, 1, "{stats:#?}");
    assert_eq!(stats.never_executed, 1, "{stats:#?}");
    assert_eq!(
        stats.seed_skips,
        ["public.ft: foreign table: not seedable"],
        "{stats:#?}"
    );
}

#[test]
fn strict_seeding_fails_a_query_over_an_unseeded_relation() {
    // Case F. SAFETY: nextest runs each test in a process of its own, and
    // nothing else runs in this one yet; the mirror reads the variable
    // when it starts.
    unsafe { std::env::set_var("PG_SANITY_STRICT_SEED", "1") };
    let db = catalog(CASE_C);
    let (result, divergence) = db.analyze_checked(CASE_C_QUERY);
    result.unwrap();
    let divergence = divergence.expect("strict seeding fails the query");
    assert_eq!(divergence.kind, DivergenceKind::UnseededRead);
    assert!(divergence.message.contains(CASE_C_QUERY), "{divergence}");
    assert!(
        divergence
            .message
            .contains("read a relation the seeder left empty: public.ft (skipped public.ft: foreign table: not seedable)"),
        "{divergence}"
    );
    assert!(
        divergence.message.contains("executed in no scenario"),
        "{divergence}"
    );
}
