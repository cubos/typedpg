//! Code the analyzer couldn't follow: what it may change that later
//! analysis reads fails its migration statement (see `ddl::uncertain`);
//! what changes only rows — or a refreshed materialized view, a temporary
//! table dropped on commit — stays accepted. No bound is read afterwards:
//! checks use the catalog as it certainly is. Under `pg_sanity` the mirror
//! takes the failure as expected (`pg_sanity_tainted`).

use crate::common::*;

fn relation(db: &PgCatalog, name: &str) -> typedpg_analyzer::PgClassOid {
    db.resolve_table(Some("public"), name).unwrap().oid
}

/// Apply `migrations` in order: one fails with the error of code whose
/// effect on what typedpg reads can't be followed — `code` (how the error
/// names it) may do `what` — whose advice names that migration. The
/// error, as `apply_migration` reports it.
#[track_caller]
fn fails_structurally(migrations: &[(&str, &str)], code: &str, what: &str) -> String {
    let mut db = PgCatalog::new().unwrap();
    for (name, sql) in migrations {
        if let Err(err) = db.apply_migration(name, sql) {
            let err = err.to_string();
            let stem = name.trim_end_matches(".sql");
            assert!(
                err.starts_with(&format!(
                    "typedpg can't follow what {code} does to the schema: {what}. Rewrite it as \
                     plain statements typedpg can follow; if this migration has already run, \
                     rewrite it equivalently and record it without running it: `cargo typedpg \
                     migrate accept {stem}` (`npx typedpg migrate accept {stem}`)"
                )),
                "{err}"
            );
            return err;
        }
    }
    panic!("no migration failed");
}

/// What [`fails_structurally`] expects of code that may create, alter or
/// drop relations (or do anything to the schema).
const ANY_STRUCTURE: &str = "it may create, alter or drop tables, types, routines, triggers or \
                             other objects, or run statements of a kind typedpg can't tell";

#[test]
fn an_if_on_the_catalog_runs_the_branch_the_catalog_selects_and_the_rest_runs() {
    // `IF EXISTS (SELECT FROM pg_publication ...)` is decided from the
    // catalog: no such publication, so the branch doesn't run — and the
    // statements after the IF do (they used to be dropped with the block).
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE unc_if_t (a int, b int);
         DO $$
         BEGIN
           IF EXISTS (SELECT 1 FROM pg_publication WHERE pubname = 'unc_if_pub'
                      AND NOT puballtables) THEN
             EXECUTE 'ALTER PUBLICATION unc_if_pub DROP TABLE public.unc_if_t';
           END IF;
           EXECUTE 'ALTER TABLE unc_if_t DROP COLUMN b';
           IF EXISTS (SELECT 1 FROM pg_publication_tables WHERE pubname = 'unc_if_pub'
                      AND schemaname = 'public' AND tablename = 'unc_if_t') THEN
             RAISE EXCEPTION 'unreached';
           END IF;
         END $$;",
    )]);
    let err = db.analyze("SELECT b FROM unc_if_t").unwrap_err();
    assert!(
        err.to_string().starts_with("column \"b\" does not exist"),
        "{err}"
    );
}

#[test]
fn create_role_unless_it_exists_through_an_exception_handler() {
    // The second block's CREATE ROLE fails; whether `duplicate_object`
    // catches it isn't known to the analyzer, but the handler does
    // nothing, so nothing is uncertain.
    let db = build_db(&[
        (
            "0001.sql",
            "CREATE TABLE unc_dup_t (id int);
             DO $$ BEGIN CREATE ROLE unc_dup_r NOLOGIN;
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;",
        ),
        (
            "0002.sql",
            "DO $$ BEGIN CREATE ROLE unc_dup_r NOLOGIN;
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;
             GRANT SELECT ON unc_dup_t TO unc_dup_r;",
        ),
    ]);
    assert!(db.role_exists("unc_dup_r"));
    db.analyze_as("SELECT id FROM unc_dup_t", "unc_dup_r")
        .unwrap();
    let err = db
        .analyze_as("INSERT INTO unc_dup_t VALUES (1)", "unc_dup_r")
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("permission denied for table unc_dup_t"),
        "{err}"
    );
}

#[test]
fn loops_over_constants_run_each_iteration() {
    // FOREACH over an array of constants, FOR over VALUES and over an
    // integer range run iteration by iteration, `format()` building each
    // statement.
    let db = build_db(&[(
        "0001.sql",
        "CREATE ROLE unc_const_app;
         DO $$
         DECLARE t text; r record; i int;
         BEGIN
           FOREACH t IN ARRAY ARRAY['unc_const_a', 'unc_const_b'] LOOP
             EXECUTE format('CREATE TABLE %I (id int)', t);
             IF t = 'unc_const_b' THEN
               EXECUTE format('COMMENT ON TABLE %I IS %L', t, 'the second');
             END IF;
           END LOOP;
           FOR r IN SELECT * FROM (VALUES ('unc_const_a', 'SELECT'),
                                          ('unc_const_b', 'INSERT')) AS v (tab, priv) LOOP
             EXECUTE format('GRANT %s ON %I TO %I', r.priv, r.tab, 'unc_const_app');
           END LOOP;
           FOR i IN 1..2 LOOP
             EXECUTE format('CREATE TABLE %1$I_%2$s (id int)', 'unc_const_n', i);
           END LOOP;
         END $$;",
    )]);
    for table in [
        "unc_const_a",
        "unc_const_b",
        "unc_const_n_1",
        "unc_const_n_2",
    ] {
        relation(&db, table);
    }
    db.analyze_as("SELECT id FROM unc_const_a", "unc_const_app")
        .unwrap();
    db.analyze_as("INSERT INTO unc_const_b VALUES (1)", "unc_const_app")
        .unwrap();
    // Known, so certain: the grants were exactly these.
    let err = db
        .analyze_as("SELECT id FROM unc_const_b", "unc_const_app")
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("permission denied for table unc_const_b"),
        "{err}"
    );
}

/// The setup of the trigger toggling tests, at prefix `p` (unique per
/// test: roles are cluster-global under `pg_sanity`): a granting
/// trigger on both tables (it fires on INSERT/UPDATE, so whether it is
/// disabled is observable: firing it would grant).
fn trigger_setup(p: &str) -> String {
    format!(
        "CREATE ROLE {p}_app;
         CREATE TABLE {p}_secret (id int);
         CREATE FUNCTION {p}_grant() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           EXECUTE 'GRANT SELECT ON {p}_secret TO {p}_app';
           RETURN NEW;
         END $$;
         CREATE TABLE {p}_a (x text);
         CREATE TABLE {p}_b (y text);
         CREATE TRIGGER {p}_grant_a BEFORE INSERT OR UPDATE ON {p}_a
           FOR EACH ROW EXECUTE FUNCTION {p}_grant();
         CREATE TRIGGER {p}_grant_b BEFORE INSERT OR UPDATE ON {p}_b
           FOR EACH ROW EXECUTE FUNCTION {p}_grant();"
    )
}

/// The plain rewrite: `tables` is a constant array (grown with `||`
/// from its DECLARE default), so the `ALTER TABLE … DISABLE/ENABLE
/// TRIGGER USER` loops over it are certain statements.
fn toggling_do_block(p: &str, enable: bool) -> String {
    let enable_loop = if enable {
        "FOREACH one IN ARRAY tables LOOP
           EXECUTE format('ALTER TABLE %I ENABLE TRIGGER USER', one);
         END LOOP;"
    } else {
        ""
    };
    format!(
        "DO $map$
         DECLARE
           tables text[] := ARRAY['{p}_a','{p}_b'];
           one text;
         BEGIN
           tables := tables || ARRAY['{p}_a'];
           FOREACH one IN ARRAY tables LOOP
             EXECUTE format('ALTER TABLE %I DISABLE TRIGGER USER', one);
           END LOOP;
           UPDATE {p}_a SET x = x;
           {enable_loop}
         END $map$;"
    )
}

/// The migration as first written: `tables` comes from a `SELECT … INTO`
/// over `unnest` of a known constant. The analyzer evaluates no query,
/// so the loops over it are not followable and the DO block fails.
fn toggling_do_block_from_select(p: &str) -> String {
    format!(
        "DO $map$
         DECLARE
           columns constant text[][] := ARRAY[['{p}_a','x'],['{p}_b','y'],['{p}_a','x']];
           tables text[];
           one text;
         BEGIN
           SELECT array_agg(DISTINCT t) INTO tables FROM unnest(columns[:][1:1]) AS t;
           tables := tables || ARRAY['{p}_a'];
           FOREACH one IN ARRAY tables LOOP
             EXECUTE format('ALTER TABLE %I DISABLE TRIGGER USER', one);
           END LOOP;
           UPDATE {p}_a SET x = x;
           FOREACH one IN ARRAY tables LOOP
             EXECUTE format('ALTER TABLE %I ENABLE TRIGGER USER', one);
           END LOOP;
         END $map$;"
    )
}

#[test]
fn a_do_block_toggling_triggers_over_known_tables_runs_certainly() {
    // Disable then enable over the known tables: the UPDATE in between
    // writes rows with the triggers off (no grant), and afterwards the
    // triggers are enabled again — an INSERT fires the granting
    // trigger, which fails that statement.
    let p = "uncmap";
    assert_denied_on_secret(
        &build_db(&[(
            "0001.sql",
            &format!("{}\n{}", trigger_setup(p), toggling_do_block(p, true)),
        )]),
        p,
    );
    let mut db = build_db(&[(
        "0001.sql",
        &format!("{}\n{}", trigger_setup(p), toggling_do_block(p, true)),
    )]);
    let err = db
        .apply_migration(
            "0002_insert.sql",
            &format!("INSERT INTO {p}_a VALUES ('v');"),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(
            "typedpg can't follow what the code this statement runs does to the schema: \
             it may grant or revoke privileges"
        ),
        "{err}"
    );
}

#[test]
fn a_do_block_disabling_triggers_over_known_tables_leaves_them_disabled() {
    // Without the enable loop the DISABLE is certain either way: the
    // trigger state afterwards is exactly what a plain `ALTER TABLE …
    // DISABLE TRIGGER USER` leaves (the INSERT does not fire it).
    let p = "uncdis";
    let mut db = build_db(&[(
        "0001.sql",
        &format!("{}\n{}", trigger_setup(p), toggling_do_block(p, false)),
    )]);
    db.apply_sql(&format!("INSERT INTO {p}_a VALUES ('v');"))
        .unwrap();
    assert_denied_on_secret(&db, p);
    drop(db);
    // The same state from the plain statement, for comparison.
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}\nALTER TABLE {p}_a DISABLE TRIGGER USER;\n\
             ALTER TABLE {p}_b DISABLE TRIGGER USER;",
            trigger_setup(p)
        ),
    )]);
    assert_denied_on_secret(&db, p);
}

#[test]
fn a_do_block_toggling_triggers_over_a_select_into_fails_the_migration() {
    // No query is evaluated: which tables the loops disable and enable
    // (and the UPDATE between them) can't be followed, so the DO block
    // fails — rewrite it over a constant array, as above.
    let p = "unctogsel";
    fails_structurally(
        &[(
            "0001.sql",
            &format!("{}\n{}", trigger_setup(p), toggling_do_block_from_select(p)),
        )],
        "this DO block",
        TRIGGERS,
    );
}

fn assert_denied_on_secret(db: &PgCatalog, p: &str) {
    assert_denied(
        db,
        &format!("{p}_app"),
        &format!("SELECT id FROM {p}_secret"),
        &format!("{p}_secret"),
    );
}

#[test]
fn loops_over_known_array_values_run_each_iteration() {
    // No query is evaluated: loops run over constants — a literal
    // (SLICE rows subscripted in the body), a variable's array grown
    // with `||` from NULL and from a DECLARE default, a subscript
    // slice of a two-dimensional one.
    let db = build_db(&[(
        "0001.sql",
        "DO $$
         DECLARE pair text[]; one text;
         BEGIN
           FOREACH pair SLICE 1 IN ARRAY ARRAY[['uc_a','x'],['uc_b','y']] LOOP
             EXECUTE format('CREATE TABLE %I (%I text)', pair[1], pair[2]);
           END LOOP;
           FOREACH one IN ARRAY ARRAY['uc_e'] LOOP
             EXECUTE format('CREATE TABLE %I (id int)', one);
           END LOOP;
         END $$;
         DO $$
         DECLARE
           columns constant text[][] := ARRAY[['uc_f','x'],['uc_g','y']];
           tables text[];
           one text;
         BEGIN
           tables := tables || ARRAY['uc_h'];
           tables := tables || ARRAY['uc_i','uc_j'];
           FOREACH one IN ARRAY columns[:][1:1] LOOP
             EXECUTE format('CREATE TABLE %I (id int)', one);
           END LOOP;
           FOREACH one IN ARRAY tables LOOP
             EXECUTE format('CREATE TABLE %I (id int)', one);
           END LOOP;
         END $$;",
    )]);
    for table in [
        "uc_a", "uc_b", "uc_e", "uc_f", "uc_g", "uc_h", "uc_i", "uc_j",
    ] {
        relation(&db, table);
    }
    db.analyze("SELECT x FROM uc_a").unwrap();
    db.analyze("SELECT y FROM uc_b").unwrap();
}

#[test]
fn search_path_saved_and_restored_through_variables() {
    // An extension script's idiom: save the setting, change it, restore
    // it from the variable.
    let db = build_db(&[(
        "0001.sql",
        "CREATE SCHEMA unc_path;
         SET search_path = unc_path, public;
         DO $$
         DECLARE old_path text := pg_catalog.current_setting('search_path');
         BEGIN
           PERFORM pg_catalog.set_config('search_path', 'public', true);
           PERFORM pg_catalog.set_config('search_path', old_path, true);
         END $$;
         CREATE TABLE unc_path_t (id int);",
    )]);
    db.resolve_table(Some("unc_path"), "unc_path_t").unwrap();
}

#[test]
fn a_fully_unknown_execute_fails_the_migration() {
    // The string comes from a table: it may have created anything — a
    // later statement on what it may have created can't be checked. The
    // DO block fails.
    fails_structurally(
        &[(
            "0001_any.sql",
            "CREATE TABLE unc_any_stmts (sql text);
             DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT sql FROM unc_any_stmts LOOP
                 EXECUTE r.sql;
               END LOOP;
             END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn routines_redefined_from_their_definition_fail_the_migration() {
    // `pg_get_functiondef`, rewritten and executed: the routine's
    // definition is unknown (a query calling it, a default running it,
    // would see a body the analyzer doesn't know). The DO block fails.
    fails_structurally(
        &[(
            "0001_redefine.sql",
            "CREATE FUNCTION unc_def_f() RETURNS text LANGUAGE sql AS $$ SELECT 'old' $$;
             DO $$
             DECLARE f record; rewritten text;
             BEGIN
               FOR f IN SELECT pg_get_functiondef(p.oid) AS definition
                          FROM pg_proc AS p WHERE p.proname = 'unc_def_f' LOOP
                 rewritten := replace(f.definition, '''old''', '''new''');
                 IF rewritten = f.definition THEN
                   RAISE EXCEPTION 'nothing to rewrite';
                 END IF;
                 EXECUTE rewritten;
               END LOOP;
             END $$;
             CREATE TABLE unc_def_t (id int);",
        )],
        "this DO block",
        "it may redefine existing functions or procedures",
    );
}

#[test]
fn a_role_set_per_row_fails_the_migration() {
    // `set_config('role', …)` the analyzer can't follow: every later
    // statement may run as any role (PG: `{p}_app` owns the table created
    // next). The statement fails.
    for (p, statement) in [
        (
            "uncsrs",
            "SELECT set_config('role', name, false) FROM uncsrs_names LIMIT 1;",
        ),
        (
            "uncsru",
            "UPDATE uncsru_names SET name = set_config('role', name, false);",
        ),
    ] {
        fails_structurally(
            &[(
                "0001_role.sql",
                &format!(
                    "CREATE ROLE {p}_app;
                     GRANT CREATE ON SCHEMA public TO {p}_app;
                     CREATE TABLE {p}_names (name text);
                     INSERT INTO {p}_names VALUES ('{p}_app');
                     {statement}
                     CREATE TABLE {p}_owned (id int);
                     RESET ROLE;"
                ),
            )],
            "the code this statement runs",
            ANY_STRUCTURE,
        );
    }
}

#[test]
fn pgmq_queues_created_per_row_fail_the_migration() {
    // Queues created per row: tables the analyzer can't name (a queue
    // created by a top-level `SELECT pgmq.create('q')` is followed).
    fails_structurally(
        &[(
            "0001_queues.sql",
            "CREATE EXTENSION pgmq;
             SELECT pgmq.create(q) FROM (VALUES ('a'), ('b')) v(q);",
        )],
        "the code this statement runs",
        ANY_STRUCTURE,
    );
}

#[test]
fn relations_created_out_of_sight_fail_the_migration() {
    // Partitions, a unique index, a temporary table that outlives its
    // transaction, tables whose quoted names hold an unknown part: a later
    // statement may route a row to them, use them as an `ON CONFLICT`
    // arbiter, resolve a name to them (PG accepts all of it). The
    // statement creating them fails.
    for (setup, statement, code) in [
        (
            "CREATE TABLE uncrel_ev (at date) PARTITION BY RANGE (at);
             CREATE TABLE uncrel_months (d date);
             INSERT INTO uncrel_months VALUES ('2026-03-01');",
            "DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT d FROM uncrel_months LOOP
                 EXECUTE format(
                   'CREATE TABLE %I PARTITION OF uncrel_ev FOR VALUES FROM (%L) TO (%L)',
                   'uncrel_ev_' || to_char(r.d, 'YYYYMM'), r.d, r.d + interval '1 month');
               END LOOP;
             END $$;",
            "this DO block",
        ),
        (
            "CREATE TABLE uncrel_ev (d date) PARTITION BY RANGE (d);
             CREATE FUNCTION uncrel_mkpart(d date) RETURNS void LANGUAGE plpgsql AS $$
             BEGIN
               EXECUTE format(
                 'CREATE TABLE IF NOT EXISTS %I PARTITION OF uncrel_ev FOR VALUES FROM (%L) TO (%L)',
                 'uncrel_ev_' || to_char(d, 'YYYYMMDD'), d, d + 1);
             END $$;",
            "SELECT uncrel_mkpart(d::date)
               FROM generate_series('2026-01-01'::date, '2026-01-03'::date, '1 day') d;",
            "the code this statement runs",
        ),
        (
            "CREATE TABLE uncrel_post (slug text, n int);
             CREATE TABLE uncrel_cols (c text);
             INSERT INTO uncrel_cols VALUES ('slug');",
            "DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT c FROM uncrel_cols LOOP
                 EXECUTE format('CREATE UNIQUE INDEX ON uncrel_post (%I)', r.c);
               END LOOP;
             END $$;",
            "this DO block",
        ),
        (
            "CREATE TABLE uncrel_scratch (id int);
             CREATE TABLE uncrel_cols (c text);
             INSERT INTO uncrel_cols VALUES ('x');
             CREATE FUNCTION uncrel_tmp(n text) RETURNS text LANGUAGE plpgsql AS $$
             BEGIN CREATE TEMP TABLE IF NOT EXISTS uncrel_scratch (v text); RETURN n; END $$;",
            "SELECT uncrel_tmp(c) FROM uncrel_cols;",
            "the code this statement runs",
        ),
        (
            "CREATE TABLE uncrel_sfx (s text);
             INSERT INTO uncrel_sfx VALUES ('x');",
            "DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT s FROM uncrel_sfx LOOP
                 EXECUTE 'CREATE TABLE \"uncrel_q_' || r.s || '\" (id int)';
               END LOOP;
             END $$;",
            "this DO block",
        ),
        (
            "CREATE SCHEMA uncrel_logs;
             CREATE TABLE uncrel_u (id int, x text);
             INSERT INTO uncrel_u VALUES (1, 'a');
             CREATE FUNCTION uncrel_mk(v text) RETURNS text LANGUAGE plpgsql
               SET search_path = uncrel_logs AS $$
             BEGIN CREATE TABLE IF NOT EXISTS uncrel_audit (v text); RETURN v; END $$;",
            "UPDATE uncrel_u SET x = uncrel_mk(x);",
            "the code this statement runs",
        ),
    ] {
        fails_structurally(
            &[("0001_setup.sql", setup), ("0002_create.sql", statement)],
            code,
            ANY_STRUCTURE,
        );
    }
}

#[test]
fn a_procedure_creating_a_table_on_a_branch_fails_the_migration() {
    // The branch depends on the argument: the table may be created (here
    // the branch then raises — what the analyzer doesn't look past).
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE PROCEDURE unc_maybe(x int) LANGUAGE plpgsql AS $$
         BEGIN
           IF x > 0 THEN
             CREATE TABLE unc_maybe_z (a int);
           END IF;
         END $$;",
    )
    .unwrap();
    let err = db
        .apply_migration("0002_call.sql", "CALL unc_maybe(0);")
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(
            "typedpg can't follow what the procedure this CALL runs does to the schema: "
        ),
        "{err}"
    );
}

#[test]
fn a_trigger_fires_only_for_its_events() {
    // An AFTER DELETE trigger that grants: an INSERT doesn't fire it.
    let p = "uncevf";
    stays_denied(
        p,
        &format!(
            "CREATE TABLE {p}_b (n text);
             CREATE FUNCTION {p}_on_del() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               EXECUTE format('GRANT SELECT ON {p}_secret TO %I', OLD.n);
               RETURN OLD;
             END $$;
             CREATE TRIGGER {p}_on_del AFTER DELETE ON {p}_b
               FOR EACH ROW EXECUTE FUNCTION {p}_on_del();
             INSERT INTO {p}_b VALUES ('{p}_app');"
        ),
    );
}

#[test]
fn a_materialized_view_created_with_no_data_runs_nothing() {
    let p = "uncmnd";
    stays_denied(
        p,
        &format!(
            "CREATE TABLE {p}_names (name text);
             INSERT INTO {p}_names VALUES ('{p}_app');
             CREATE FUNCTION {p}_fn(n text) RETURNS text LANGUAGE plpgsql AS $$
             BEGIN
               EXECUTE format('GRANT SELECT ON {p}_secret TO %I', n);
               RETURN n;
             END $$;
             CREATE MATERIALIZED VIEW {p}_mv AS SELECT {p}_fn(name) FROM {p}_names
               WITH NO DATA;"
        ),
    );
}

#[test]
fn benign_code_run_out_of_sight_leaves_role_checks_certain() {
    // A trigger refreshing a materialized view, one truncating a staging
    // table, a function creating a temporary table `ON COMMIT DROP` per
    // row: none of it touches roles, privileges or the schema's structure.
    for (p, sql) in [
        (
            "uncb23",
            "CREATE TABLE uncb23_t (id int);
             CREATE MATERIALIZED VIEW uncb23_mv AS SELECT count(*) FROM uncb23_t;
             CREATE FUNCTION uncb23_refresh() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN REFRESH MATERIALIZED VIEW uncb23_mv; RETURN NULL; END $$;
             CREATE TRIGGER uncb23_refresh AFTER INSERT OR UPDATE ON uncb23_t
               FOR EACH STATEMENT EXECUTE FUNCTION uncb23_refresh();
             INSERT INTO uncb23_t VALUES (1);",
        ),
        (
            "uncb26",
            "CREATE TABLE uncb26_staging (id int);
             CREATE TABLE uncb26_t (id int);
             CREATE FUNCTION uncb26_trunc() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN TRUNCATE uncb26_staging; RETURN NULL; END $$;
             CREATE TRIGGER uncb26_trunc AFTER INSERT ON uncb26_t
               FOR EACH STATEMENT EXECUTE FUNCTION uncb26_trunc();
             INSERT INTO uncb26_t VALUES (1);",
        ),
        (
            "uncb24",
            "CREATE TABLE uncb24_t (id int, x text);
             INSERT INTO uncb24_t VALUES (1, 'a');
             CREATE FUNCTION uncb24_tmp(n text) RETURNS text LANGUAGE plpgsql AS $$
             BEGIN
               CREATE TEMP TABLE IF NOT EXISTS uncb24_scratch (v text) ON COMMIT DROP;
               RETURN n;
             END $$;
             UPDATE uncb24_t SET x = uncb24_tmp(x);",
        ),
    ] {
        stays_denied(p, sql);
    }
}

#[test]
fn temporary_tables_dropped_on_commit_leave_the_migration_certain() {
    // Temporary tables created per row, `ON COMMIT DROP` (of names only the
    // code knows): gone with the transaction. What follows — in it and
    // after — is certain, and real errors stay errors.
    const SETUP: &str = "CREATE ROLE uncocd_app;
         CREATE TABLE uncocd_t (id int, x text);
         INSERT INTO uncocd_t VALUES (1, 'a');
         CREATE FUNCTION uncocd_tmp(v text) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           EXECUTE format('CREATE TEMP TABLE IF NOT EXISTS %I (v text) ON COMMIT DROP',
                          'scratch_' || v);
           CREATE TEMP TABLE IF NOT EXISTS uncocd_scratch (v text) ON COMMIT DROP;
           RETURN v;
         END $$;
         UPDATE uncocd_t SET x = uncocd_tmp(x);";
    let db = build_db(&[
        ("0001.sql", SETUP),
        (
            "0002.sql",
            "ALTER TABLE uncocd_t ADD COLUMN z int;
             GRANT SELECT ON uncocd_t TO uncocd_app;",
        ),
    ]);
    db.analyze_as("SELECT z FROM uncocd_t", "uncocd_app")
        .unwrap();
    drop(db);
    for (statement, error) in [
        (
            "INSERT INTO uncocd_tpyo VALUES (1);",
            "relation \"uncocd_tpyo\" does not exist",
        ),
        (
            "DROP INDEX uncocd_idx_tpyo;",
            "index \"uncocd_idx_tpyo\" does not exist",
        ),
        (
            "CREATE FUNCTION uncocd_f(r uncocd_nosuchtype) RETURNS int LANGUAGE sql \
             AS 'SELECT 1';",
            "type",
        ),
    ] {
        let mut db = build_db(&[("0001.sql", SETUP)]);
        let err = db.apply_sql(statement).unwrap_err().to_string();
        assert!(err.starts_with(error), "{statement}: {err}");
        assert!(err.contains("does not exist"), "{statement}: {err}");
    }
}

#[test]
fn a_temporary_table_created_out_of_sight_matters_until_its_transaction_ends() {
    // `mk` creates, per row, a temporary table `ON COMMIT DROP` of a name
    // only the rows tell. In the same transaction, a relation named
    // without a schema may be it: PG inserts into the temporary table, and
    // grants on it rather than on `public.unctmp_s`. The statement fails;
    // after COMMIT it is gone, and what follows is certain.
    const SETUP: &str = "CREATE ROLE unctmp_app;
         CREATE TABLE unctmp_s (id int);
         CREATE TABLE unctmp_nn (n text);
         INSERT INTO unctmp_nn VALUES ('unctmp_tmpx');
         CREATE FUNCTION unctmp_mk(n text) RETURNS void LANGUAGE plpgsql AS $$
         BEGIN EXECUTE format('CREATE TEMP TABLE %I (id int) ON COMMIT DROP', n); END $$;";
    for statement in [
        "INSERT INTO unctmp_tmpx VALUES (1);",
        "GRANT SELECT ON unctmp_s TO unctmp_app;",
    ] {
        let mut db = build_db(&[("0001_setup.sql", SETUP)]);
        let err = db
            .apply_migration(
                "0002_tmp.sql",
                &format!("SELECT unctmp_mk(n) FROM unctmp_nn; {statement}"),
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "typedpg can't follow what this statement refers to: code earlier in its \
                 transaction may have created a temporary table typedpg can't follow, which a \
                 relation named without a schema may be. Name the relation with its schema, or \
                 rewrite the code creating the temporary table as plain statements typedpg can \
                 follow; if this migration has already run, rewrite it equivalently and record \
                 it without running it: `cargo typedpg migrate accept 0002_tmp` (`npx typedpg \
                 migrate accept 0002_tmp`)"
            ),
            "{statement}: {err}"
        );
    }
    // A later transaction.
    let db = build_db(&[
        ("0001_setup.sql", SETUP),
        ("0002_tmp.sql", "SELECT unctmp_mk(n) FROM unctmp_nn;"),
        ("0003_grant.sql", "GRANT SELECT ON unctmp_s TO unctmp_app;"),
    ]);
    db.analyze_as("SELECT id FROM unctmp_s", "unctmp_app")
        .unwrap();
}

#[track_caller]
fn assert_denied(db: &PgCatalog, role: &str, sql: &str, table: &str) {
    let err = db.analyze_as(sql, role).unwrap_err();
    assert!(
        err.to_string()
            .starts_with(&format!("permission denied for table {table}")),
        "{role} running {sql}: {err}"
    );
}

fn copy_grants(p: &str) -> String {
    format!(
        "DO $$
         DECLARE grant_ record;
         BEGIN
           FOR grant_ IN
             SELECT c.oid::regclass::text AS object, a.privilege_type AS privilege
               FROM pg_class AS c, aclexplode(c.relacl) AS a
              WHERE a.grantee = (SELECT oid FROM pg_roles WHERE rolname = '{p}_old')
           LOOP
             EXECUTE format('GRANT %s ON %s TO {p}_new', grant_.privilege, grant_.object);
           END LOOP;
         END $$;"
    )
}

fn add_members(p: &str) -> String {
    format!(
        "DO $$
         DECLARE m record;
         BEGIN
           FOR m IN SELECT db_role FROM {p}_machines WHERE db_role IS NOT NULL LOOP
             EXECUTE format('GRANT {p}_new TO %I', m.db_role);
           END LOOP;
         END $$;"
    )
}

fn before_the_loops(p: &str) -> String {
    format!(
        "CREATE TABLE {p}_machines (db_role text);
         CREATE TABLE {p}_early_hits (key text NOT NULL);
         CREATE ROLE {p}_old NOLOGIN;
         GRANT SELECT ON {p}_machines TO {p}_old;
         GRANT DELETE ON {p}_early_hits TO {p}_old;
         CREATE ROLE {p}_new NOLOGIN;
         CREATE ROLE {p}_early;
         GRANT SELECT ON {p}_early_hits TO {p}_early;"
    )
}

fn over_names(p: &str, body: &str) -> String {
    format!(
        "DO $$
         DECLARE r record;
         BEGIN
           FOR r IN SELECT name FROM {p}_names LOOP
             {body}
           END LOOP;
         END $$;"
    )
}

fn granting_function(p: &str, options: &str) -> String {
    format!(
        "CREATE FUNCTION {p}_grant(name text) RETURNS void LANGUAGE plpgsql {options} AS $$
         BEGIN
           EXECUTE format('GRANT SELECT ON {p}_t TO %I', name);
         END $$;"
    )
}

fn granted_setup(p: &str) -> String {
    format!(
        "CREATE ROLE {p}_app;
         CREATE TABLE {p}_t (id int);
         CREATE TABLE {p}_names (name text);
         INSERT INTO {p}_names VALUES ('{p}_app');"
    )
}

fn indirect_setup(p: &str) -> String {
    format!(
        "CREATE ROLE {p}_app;
         CREATE TABLE {p}_t (id int);
         CREATE TABLE {p}_names (name text);
         INSERT INTO {p}_names VALUES ('{p}_app');
         CREATE FUNCTION {p}_fn(n text) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           EXECUTE format('GRANT SELECT ON {p}_t TO %I', n);
           RETURN n;
         END $$;"
    )
}

fn stays_denied(p: &str, sql: &str) -> PgCatalog {
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "CREATE ROLE {p}_app;
             CREATE TABLE {p}_secret (id int);
             {sql}"
        ),
    )]);
    assert_denied(
        &db,
        &format!("{p}_app"),
        &format!("SELECT id FROM {p}_secret"),
        &format!("{p}_secret"),
    );
    db
}

// ─── What code the analyzer couldn't follow may do ─────────────────────────
//
// Each of these migrations ran code out of sight that may change what
// later analysis reads: the statement running it fails.

const PRIVILEGES: &str = "it may grant or revoke privileges";
const MEMBERSHIPS: &str = "it may grant or revoke role memberships";
const ROLES: &str = "it may create, alter, drop or rename roles, or change their \
                     attributes or settings";
const OWNERS: &str = "it may change object owners";
const TRIGGERS: &str = "it may enable or disable triggers";
const ROW_SECURITY: &str = "it may turn row-level security on or off";
const DEFAULT_PRIVILEGES: &str = "it may change default privileges";
const CUSTOM_SETTINGS: &str = "it may change custom settings typedpg reads";

#[test]
fn a_grant_in_a_loop_over_rows_fails_the_migration() {
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE ROLE unc_loop_app;
             CREATE TABLE unc_loop_t (id int);
             CREATE TABLE unc_loop_names (name text);
             DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT name FROM unc_loop_names LOOP
                 EXECUTE format('GRANT SELECT ON %I TO unc_loop_app', r.name);
               END LOOP;
             END $$;",
        )],
        "this DO block",
        PRIVILEGES,
    );
}

#[test]
fn a_revoke_in_a_loop_over_rows_fails_the_migration() {
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE ROLE unc_revoke_app;
             CREATE TABLE unc_revoke_t (id int);
             CREATE TABLE unc_revoke_names (name text);
             GRANT SELECT ON unc_revoke_t TO unc_revoke_app;
             DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT name FROM unc_revoke_names LOOP
                 EXECUTE format('REVOKE SELECT ON %I FROM unc_revoke_app', r.name);
               END LOOP;
             END $$;",
        )],
        "this DO block",
        PRIVILEGES,
    );
}

#[test]
fn issue_349_granting_writers_to_machine_roles_fails_the_migration() {
    // #349: the loop may make every `machine_%` role a member of writers,
    // who may DELETE from notes. What typedpg read afterwards (who may
    // delete) is exactly what it can't follow, so the DO block fails.
    fails_structurally(
        &[
            (
                "0001_setup.sql",
                "CREATE ROLE reader;
                 CREATE ROLE writers;
                 CREATE TABLE notes (id int);
                 GRANT DELETE ON notes TO writers;",
            ),
            (
                "0002_machines.sql",
                "DO $$
                 DECLARE r record;
                 BEGIN
                   FOR r IN SELECT rolname FROM pg_roles WHERE rolname LIKE 'machine_%' LOOP
                     EXECUTE format('GRANT writers TO %I', r.rolname);
                   END LOOP;
                 END $$;",
            ),
        ],
        "this DO block",
        MEMBERSHIPS,
    );
}

#[test]
fn a_membership_granted_to_any_role_fails_the_migration() {
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE ROLE unc_member_grp;
             CREATE TABLE unc_member_machines (db_role text);
             DO $$
             DECLARE m record;
             BEGIN
               FOR m IN SELECT db_role FROM unc_member_machines LOOP
                 EXECUTE format('GRANT unc_member_grp TO %I', m.db_role);
               END LOOP;
             END $$;",
        )],
        "this DO block",
        MEMBERSHIPS,
    );
}

#[test]
fn privileges_moved_from_the_catalog_fail_the_migration() {
    // The shape of a migration moving a group's privileges to another one,
    // read from the catalog (`aclexplode`): the grant and revoke the loops
    // may run fail the DO block. The privilege and the object are pasted
    // in unquoted (`%s`): the text they hold may run anything, not only a
    // grant.
    fails_structurally(
        &[
            (
                "0001.sql",
                "CREATE ROLE unc_move_old;
                 CREATE ROLE unc_move_new;
                 CREATE TABLE unc_move_t (id int, secret text);
                 GRANT SELECT ON unc_move_t TO unc_move_old;",
            ),
            (
                "0002.sql",
                "DO $$
                 DECLARE
                   pair   record;
                   grant_ record;
                 BEGIN
                   FOR pair IN SELECT * FROM (VALUES ('unc_move_old', 'unc_move_new'))
                               AS p (old, new) LOOP
                     CONTINUE WHEN NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = pair.old);
                     FOR grant_ IN
                       SELECT c.oid::regclass::text AS object, a.privilege_type AS privilege
                         FROM pg_class AS c, aclexplode(c.relacl) AS a
                        WHERE c.relnamespace = 'public'::regnamespace
                          AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = pair.old)
                     LOOP
                       EXECUTE format('GRANT %s ON %s TO %I', grant_.privilege, grant_.object,
                                      pair.new);
                       EXECUTE format('REVOKE %s ON %s FROM %I', grant_.privilege, grant_.object,
                                      pair.old);
                     END LOOP;
                   END LOOP;
                 END $$;",
            ),
        ],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn statements_after_an_undecidable_if_fail_the_migration() {
    // The condition reads a table: the IF is uncertain (its branch may
    // grant), so the DO block fails — what follows it is never reached
    // with a catalog the grant may have changed.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE ROLE unc_after_app;
             CREATE TABLE unc_after_t (id int);
             CREATE TABLE unc_after_flags (on_ boolean);
             DO $$
             BEGIN
               IF EXISTS (SELECT 1 FROM unc_after_flags WHERE on_) THEN
                 GRANT SELECT ON unc_after_t TO unc_after_app;
               END IF;
               CREATE TABLE unc_after_u (id int);
             END $$;",
        )],
        "this DO block",
        PRIVILEGES,
    );
}

#[test]
fn triggers_toggled_over_unknown_tables_fail_the_migration() {
    // `ALTER TABLE %I DISABLE TRIGGER USER` over tables a query picked:
    // which triggers fire afterwards is what typedpg reads, so the DO
    // block fails.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE TABLE unc_trig_t (id int);
             CREATE FUNCTION unc_trig_f() RETURNS trigger LANGUAGE plpgsql
               AS $$ BEGIN RETURN NEW; END $$;
             CREATE TRIGGER unc_trig BEFORE INSERT ON unc_trig_t
               FOR EACH ROW EXECUTE FUNCTION unc_trig_f();
             DO $$
             DECLARE one text;
             BEGIN
               FOR one IN SELECT relname FROM pg_class WHERE relname LIKE 'unc_trig%' AND relkind = 'r'
               LOOP
                 EXECUTE format('ALTER TABLE %I DISABLE TRIGGER USER', one);
               END LOOP;
             END $$;",
        )],
        "this DO block",
        TRIGGERS,
    );
}

// ─── Loops over rows and the catalog ───────────────────────────────────────

#[test]
fn a_loop_copying_privileges_or_adding_members_fails_the_migration() {
    // The two #329 loops: neither a later table or role nor a later
    // certain REVOKE matters — each loop's statement fails at its own
    // DO block, before anything afterwards is read. Copying privileges
    // pastes the privilege and the object in unquoted (`%s`): that text
    // may run anything, not only a grant.
    for (loop_, what) in [
        (copy_grants("unclp"), ANY_STRUCTURE),
        (add_members("unclp"), MEMBERSHIPS),
    ] {
        let setup = before_the_loops("unclp");
        fails_structurally(
            &[("0001.sql", &setup), ("0002.sql", &loop_)],
            "this DO block",
            what,
        );
    }
    // Both loops, then a certain REVOKE of everything they may have
    // done: still fails at the first loop.
    let setup = before_the_loops("unclp");
    let both = format!("{}\n{}", copy_grants("unclp"), add_members("unclp"));
    let revoke = "REVOKE ALL ON ALL TABLES IN SCHEMA public FROM unclp_new;\n\
                  REVOKE unclp_new FROM unclp_early;";
    fails_structurally(
        &[
            ("0001.sql", &setup),
            ("0002.sql", &both),
            ("0003.sql", revoke),
        ],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn a_grant_to_public_or_default_privileges_loop_fails_the_migration() {
    // A grant that may be to PUBLIC reaches every role, whenever created;
    // default privileges reach every later object: both fail.
    for (p, body, what) in [
        (
            "uncpub",
            "EXECUTE format('GRANT DELETE ON %I TO PUBLIC', r.name);",
            PRIVILEGES,
        ),
        (
            "uncpub",
            "EXECUTE format('GRANT DELETE ON uncpub_t TO %I', r.name);",
            PRIVILEGES,
        ),
        (
            "uncpub",
            "EXECUTE format('ALTER DEFAULT PRIVILEGES GRANT DELETE ON TABLES TO %I', r.name);",
            DEFAULT_PRIVILEGES,
        ),
    ] {
        let setup = format!(
            "CREATE TABLE {p}_t (k text);
             CREATE TABLE {p}_names (name text);
             INSERT INTO {p}_names VALUES ('public');"
        );
        fails_structurally(
            &[("0001.sql", &setup), ("0002.sql", &over_names(p, body))],
            "this DO block",
            what,
        );
    }
}

#[test]
fn a_loop_altering_roles_fails_the_migration() {
    // `ALTER ROLE %I SUPERUSER` over a table's rows: later role checks
    // read attributes the analyzer can't follow.
    let p = "uncalt";
    let setup = format!(
        "CREATE TABLE {p}_names (name text);
         INSERT INTO {p}_names VALUES ('{p}_app');"
    );
    fails_structurally(
        &[
            ("0001.sql", &setup),
            (
                "0002.sql",
                &over_names(p, "EXECUTE format('ALTER ROLE %I SUPERUSER', r.name);"),
            ),
        ],
        "this DO block",
        ROLES,
    );
}

#[test]
fn a_loop_changing_owners_fails_the_migration() {
    let p = "uncown2";
    let setup = format!(
        "CREATE ROLE {p}_x;
         CREATE TABLE {p}_t (k text);
         CREATE TABLE {p}_names (name text);
         INSERT INTO {p}_names VALUES ('{p}_x');"
    );
    fails_structurally(
        &[
            ("0001.sql", &setup),
            (
                "0002.sql",
                &over_names(
                    p,
                    &format!("EXECUTE format('ALTER TABLE {p}_t OWNER TO %I', r.name);"),
                ),
            ),
        ],
        "this DO block",
        OWNERS,
    );
}

#[test]
fn a_loop_creating_roles_fails_the_migration() {
    let p = "unccr";
    let setup = format!(
        "CREATE TABLE {p}_t (k text);
         CREATE TABLE {p}_names (name text);
         INSERT INTO {p}_names VALUES ('{p}_app');"
    );
    // IN ROLE also grants a membership.
    let what = format!("{MEMBERSHIPS}; {ROLES}");
    fails_structurally(
        &[
            ("0001.sql", &setup),
            (
                "0002.sql",
                &over_names(
                    p,
                    &format!("EXECUTE format('CREATE ROLE %I IN ROLE {p}_g', r.name);"),
                ),
            ),
        ],
        "this DO block",
        &what,
    );
}

#[test]
fn a_role_quoted_around_an_unknown_part_fails_the_migration() {
    // `'GRANT … TO "' || r.name || '"'`: quotes the code writes itself
    // around a pasted name don't make it one name — it may hold a `"` and
    // run anything after it.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE ROLE uncqtd_app;
             CREATE TABLE uncqtd_t (id int);
             CREATE TABLE uncqtd_roles (name text);
             INSERT INTO uncqtd_roles VALUES ('uncqtd_app');
             DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT name FROM uncqtd_roles LOOP
                 EXECUTE 'GRANT SELECT ON uncqtd_t TO \"' || r.name || '\"';
               END LOOP;
             END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

// ─── User code the analyzer doesn't run ────────────────────────────────────

#[test]
fn a_function_called_out_of_sight_that_may_grant_fails_the_migration() {
    // Once per row, in a WHERE clause, in a DML statement, performed in a
    // loop over rows: the statement running the function fails.
    let p = "uncsel";
    let cases: Vec<(String, &str)> = vec![
        (
            format!(
                "{}\n{}\nSELECT {p}_grant(name) FROM {p}_names;",
                granted_setup(p),
                granting_function(p, "")
            ),
            "the code this statement runs",
        ),
        (
            format!(
                "{}\n{}\nSELECT name FROM {p}_names WHERE {p}_grant(name) IS NULL;",
                granted_setup(p),
                granting_function(p, "")
            ),
            "the code this statement runs",
        ),
        (
            format!(
                "{}\n{}\nCREATE TABLE {p}_log (done text);\n\
                 INSERT INTO {p}_log SELECT {p}_grant(name)::text FROM {p}_names;",
                granted_setup(p),
                granting_function(p, "")
            ),
            "the code this statement runs",
        ),
        (
            format!(
                "{}\n{}\n{}",
                granted_setup(p),
                granting_function(p, ""),
                over_names(p, &format!("PERFORM {p}_grant(r.name);"))
            ),
            "this DO block",
        ),
    ];
    for (sql, code) in &cases {
        fails_structurally(&[("0001.sql", sql)], code, PRIVILEGES);
    }
}

#[test]
fn a_function_called_in_an_expression_that_may_grant_fails_the_migration() {
    // An assignment, a condition: PG runs the function; the analyzer only
    // computes its value (on a copy of the catalog). The DO block fails.
    for (p, statement) in [
        ("uncasg", "v := uncasg_check(r.name);"),
        ("uncif", "IF uncif_check(r.name) THEN NULL; END IF;"),
    ] {
        let sql = format!(
            "{}
             CREATE FUNCTION {p}_check(name text) RETURNS boolean LANGUAGE plpgsql AS $$
             BEGIN
               EXECUTE format('GRANT SELECT ON {p}_t TO %I', name);
               RETURN true;
             END $$;
             DO $$
             DECLARE r record; v boolean;
             BEGIN
               FOR r IN SELECT name FROM {p}_names LOOP
                 {statement}
               END LOOP;
             END $$;",
            granted_setup(p),
        );
        fails_structurally(&[("0001.sql", &sql)], "this DO block", PRIVILEGES);
    }
}

#[test]
fn a_security_definer_or_set_routine_that_may_grant_fails_the_migration() {
    // Its body runs as its owner, or under its settings: the analyzer
    // doesn't run it, and the statement running it fails.
    let p = "uncsdf";
    let sql = format!(
        "{}
         {}
         SELECT {p}_grant('{p}_app');",
        granted_setup(p),
        granting_function(p, "SECURITY DEFINER")
    );
    fails_structurally(
        &[("0001.sql", &sql)],
        "the code this statement runs",
        PRIVILEGES,
    );
    let p = "uncset";
    let sql = format!(
        "{}
         CREATE PROCEDURE {p}_grant() LANGUAGE plpgsql SET work_mem = '8MB' AS $$
         BEGIN
           GRANT SELECT ON {p}_t TO {p}_app;
         END $$;
         CALL {p}_grant();",
        granted_setup(p),
    );
    fails_structurally(
        &[("0001.sql", &sql)],
        "the procedure this CALL runs",
        PRIVILEGES,
    );
    let p = "uncsdc";
    let sql = format!(
        "{}
         CREATE PROCEDURE {p}_grant() LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
           GRANT SELECT ON {p}_t TO {p}_app;
         END $$;
         DO $$ BEGIN CALL {p}_grant(); END $$;",
        granted_setup(p),
    );
    fails_structurally(&[("0001.sql", &sql)], "this DO block", PRIVILEGES);
}

#[test]
fn a_trigger_a_write_fires_that_may_grant_fails_the_migration() {
    let p = "unctrg";
    let sql = format!(
        "{}
         CREATE FUNCTION {p}_on_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           EXECUTE format('GRANT SELECT ON {p}_t TO %I', NEW.name);
           RETURN NEW;
         END $$;
         CREATE TABLE {p}_members (name text);
         CREATE TRIGGER {p}_grant AFTER INSERT ON {p}_members
           FOR EACH ROW EXECUTE FUNCTION {p}_on_insert();
         INSERT INTO {p}_members VALUES ('{p}_app');",
        granted_setup(p),
    );
    fails_structurally(
        &[("0001.sql", &sql)],
        "the code this statement runs",
        PRIVILEGES,
    );
}

#[test]
fn an_event_trigger_that_may_grant_fails_the_migration() {
    // The event trigger grants on each table created while it exists: the
    // CREATE TABLE firing it fails. The object's identity is pasted in
    // unquoted (`%s`): that text may run anything, not only a grant.
    let p = "uncevt";
    let sql = format!(
        "CREATE ROLE {p}_app;
         CREATE FUNCTION {p}_on_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$
         DECLARE obj record;
         BEGIN
           FOR obj IN SELECT * FROM pg_event_trigger_ddl_commands()
                      WHERE command_tag = 'CREATE TABLE' LOOP
             EXECUTE format('GRANT SELECT ON %s TO {p}_app', obj.object_identity);
           END LOOP;
         END $$;
         CREATE EVENT TRIGGER {p}_grant ON ddl_command_end
           EXECUTE FUNCTION {p}_on_ddl();
         CREATE TABLE {p}_t (id int);"
    );
    fails_structurally(
        &[("0001.sql", &sql)],
        "the code this statement runs",
        ANY_STRUCTURE,
    );
}

#[test]
fn a_policys_function_that_may_grant_fails_the_migration() {
    // Row-level security applies to the writer: its policy's WITH CHECK
    // runs the function (which the superuser analysis walk bypasses).
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE ROLE uncpol_writer;
             CREATE ROLE uncpol_app;
             CREATE TABLE uncpol_t (id int);
             CREATE TABLE uncpol_names (name text);
             INSERT INTO uncpol_names VALUES ('uncpol_app');
             CREATE FUNCTION uncpol_g(n text) RETURNS text LANGUAGE plpgsql SECURITY DEFINER AS $$
             BEGIN EXECUTE format('GRANT SELECT ON uncpol_t TO %I', n); RETURN n; END $$;
             CREATE TABLE uncpol_rt (n text);
             ALTER TABLE uncpol_rt ENABLE ROW LEVEL SECURITY;
             CREATE POLICY uncpol_p ON uncpol_rt WITH CHECK (uncpol_g(n) IS NOT NULL);
             GRANT INSERT ON uncpol_rt TO uncpol_writer;
             SET ROLE uncpol_writer;
             INSERT INTO uncpol_rt SELECT name FROM uncpol_names;",
        )],
        "the code this statement runs",
        PRIVILEGES,
    );
}

#[test]
fn an_aggregates_transition_function_that_may_grant_fails_the_migration() {
    let p = "uncagg";
    fails_at_grant(
        p,
        &format!(
            "CREATE FUNCTION {p}_sf(s text, n text) RETURNS text LANGUAGE sql
               AS $$ SELECT {p}_fn(n) $$;
             CREATE AGGREGATE {p}_agg(text) (sfunc = {p}_sf, stype = text);"
        ),
        &format!("SELECT {p}_agg(name) FROM {p}_names;"),
    );
}

#[test]
fn a_write_through_a_view_fires_its_base_tables_triggers() {
    let p = "uncvbt";
    fails_at_grant(
        p,
        &format!(
            "CREATE TABLE {p}_b (n text);
             CREATE VIEW {p}_bv AS SELECT n FROM {p}_b;
             CREATE FUNCTION {p}_on_b() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM {p}_fn(NEW.n); RETURN NEW; END $$;
             CREATE TRIGGER {p}_on_b AFTER INSERT ON {p}_b
               FOR EACH ROW EXECUTE FUNCTION {p}_on_b();"
        ),
        &format!("INSERT INTO {p}_bv SELECT name FROM {p}_names;"),
    );
}

#[test]
fn a_column_default_that_may_grant_fails_the_migration() {
    let p = "uncdef";
    fails_at_grant(
        p,
        &format!("CREATE TABLE {p}_log (n text, d text DEFAULT {p}_fn('{p}_app'));"),
        &format!("INSERT INTO {p}_log (n) SELECT name FROM {p}_names;"),
    );
}

#[test]
fn an_operators_function_that_may_grant_fails_the_migration() {
    let p = "uncopr";
    fails_at_grant(
        p,
        &format!(
            "CREATE FUNCTION {p}_op(a text, b text) RETURNS boolean LANGUAGE sql
               AS $$ SELECT {p}_fn(b) IS NOT NULL $$;
             CREATE OPERATOR ##> (LEFTARG = text, RIGHTARG = text, FUNCTION = {p}_op);"
        ),
        &format!("SELECT 1 FROM {p}_names WHERE name ##> name;"),
    );
}

#[test]
fn a_casts_function_that_may_grant_fails_the_migration() {
    let p = "unccst";
    fails_at_grant(
        p,
        &format!(
            "CREATE TYPE {p}_mood AS ENUM ('x');
             CREATE FUNCTION {p}_to_mood(n text) RETURNS {p}_mood LANGUAGE sql
               AS $$ SELECT {p}_fn(n); SELECT 'x'::{p}_mood $$;
             CREATE CAST (text AS {p}_mood) WITH FUNCTION {p}_to_mood(text);"
        ),
        &format!("SELECT name::{p}_mood FROM {p}_names;"),
    );
}

#[test]
fn a_views_function_that_may_grant_fails_the_migration() {
    let p = "uncvfn";
    fails_at_grant(
        p,
        &format!("CREATE VIEW {p}_v AS SELECT {p}_fn(name) AS x FROM {p}_names;"),
        &format!("SELECT * FROM {p}_v;"),
    );
}

#[test]
fn a_rules_action_that_may_grant_fails_the_migration() {
    let p = "uncrul";
    fails_at_grant(
        p,
        &format!(
            "CREATE TABLE {p}_log (n text);
             CREATE RULE {p}_rule AS ON INSERT TO {p}_log DO ALSO SELECT {p}_fn(NEW.n);"
        ),
        &format!("INSERT INTO {p}_log VALUES ('{p}_app');"),
    );
}

#[test]
fn a_foreign_key_cascade_to_a_granting_trigger_fails_the_migration() {
    let p = "uncfkc";
    fails_at_grant(
        p,
        &format!(
            "CREATE TABLE {p}_p (id int PRIMARY KEY);
             CREATE TABLE {p}_c (p int REFERENCES {p}_p ON DELETE CASCADE, n text);
             INSERT INTO {p}_p VALUES (1);
             INSERT INTO {p}_c VALUES (1, '{p}_app');
             CREATE FUNCTION {p}_on_c() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM {p}_fn(OLD.n); RETURN OLD; END $$;
             CREATE TRIGGER {p}_on_c AFTER DELETE ON {p}_c
               FOR EACH ROW EXECUTE FUNCTION {p}_on_c();"
        ),
        &format!("DELETE FROM {p}_p;"),
    );
}

/// Build [`indirect_setup`], `setup`, then `statement`: the statement
/// runs code that may grant `{p}_app` SELECT on `{p}_t`, out of sight.
#[track_caller]
fn fails_at_grant(p: &str, setup: &str, statement: &str) {
    let sql = format!("{}\n{setup}\n{statement}", indirect_setup(p));
    fails_structurally(
        &[("0001.sql", &sql)],
        "the code this statement runs",
        PRIVILEGES,
    );
}

#[test]
fn an_update_of_a_column_only_the_code_names_fails_the_migration() {
    // The UPDATE names its SET column from a row: an UPDATE OF trigger on
    // any column may fire, and it grants.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE ROLE uncuof_app;
             CREATE TABLE uncuof_t (id int, x int);
             CREATE TABLE uncuof_secret (id int);
             INSERT INTO uncuof_t VALUES (1, 0);
             CREATE FUNCTION uncuof_tg() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN GRANT SELECT ON uncuof_secret TO uncuof_app; RETURN NULL; END $$;
             CREATE TRIGGER uncuof_t_x AFTER UPDATE OF x ON uncuof_t
               FOR EACH STATEMENT EXECUTE FUNCTION uncuof_tg();
             CREATE FUNCTION uncuof_upd(c text) RETURNS void LANGUAGE plpgsql AS $$
             BEGIN EXECUTE format('UPDATE uncuof_t SET %I = 1', c); END $$;
             CREATE TABLE uncuof_cols (c text);
             INSERT INTO uncuof_cols VALUES ('x');
             SELECT uncuof_upd(c) FROM uncuof_cols;",
        )],
        "the code this statement runs",
        PRIVILEGES,
    );
}

// ─── Accepted out-of-sight effects ─────────────────────────────────────────

#[test]
fn an_event_trigger_enabling_row_security_fails_the_migration() {
    // Common in Supabase projects: every new table gets row-level
    // security. Row security is what role checks read, so the CREATE
    // TABLE firing the event trigger fails. The object's identity is
    // pasted in unquoted (`%s`): that text may run anything, not only an
    // ALTER TABLE.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE FUNCTION uncb25_rls() RETURNS event_trigger LANGUAGE plpgsql AS $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT * FROM pg_event_trigger_ddl_commands()
                        WHERE command_tag = 'CREATE TABLE' LOOP
                 EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', r.object_identity);
               END LOOP;
             END $$;
             CREATE EVENT TRIGGER uncb25_rls ON ddl_command_end EXECUTE FUNCTION uncb25_rls();
             CREATE TABLE uncb25_t (id int);",
        )],
        "the code this statement runs",
        ANY_STRUCTURE,
    );
}

#[test]
fn an_update_of_rows_in_a_loop_stays_accepted() {
    // Rows, not the catalog: a loop updating rows (plain and through
    // EXECUTE, the id quoted as a value) changes nothing typedpg reads.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE uncrows_t (id int, x int);
         INSERT INTO uncrows_t VALUES (1, 0), (2, 0);
         DO $$
         DECLARE r record;
         BEGIN
           FOR r IN SELECT id FROM uncrows_t LOOP
             UPDATE uncrows_t SET x = x + 1 WHERE id = r.id;
             EXECUTE format('UPDATE uncrows_t SET x = x + 1 WHERE id = %L', r.id);
             EXECUTE 'UPDATE uncrows_t SET x = x + 1 WHERE id = ' || quote_literal(r.id);
           END LOOP;
         END $$;",
    )]);
    db.analyze("SELECT id, x FROM uncrows_t").unwrap();
}

#[test]
fn an_update_of_rows_with_the_id_pasted_unquoted_fails_the_migration() {
    // Accepted before: the id pasted in unquoted (`%s`) is text the
    // analyzer doesn't know, which may end the UPDATE and run anything.
    // Quoting it (`%L`) keeps it accepted (above).
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE TABLE uncrowr_t (id int, x int);
             INSERT INTO uncrowr_t VALUES (1, 0);
             DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT id FROM uncrowr_t LOOP
                 EXECUTE format('UPDATE uncrowr_t SET x = x + 1 WHERE id = %s', r.id);
               END LOOP;
             END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn a_setting_no_analysis_reads_set_per_row_stays_accepted() {
    // `statement_timeout` is read by no check typedpg makes.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE uncstm_names (name text);
         INSERT INTO uncstm_names VALUES ('a');
         SELECT set_config('statement_timeout', (count(*) * 1000)::text, true)
           FROM uncstm_names;",
    )]);
}

#[test]
fn a_custom_setting_set_per_row_fails_the_migration() {
    // A custom setting is read: `current_setting('app.flag')` in a body
    // the analyzer follows decides its branches from the catalog.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE TABLE uncstm_names (name text);
             INSERT INTO uncstm_names VALUES ('on');
             SELECT set_config('app.flag', name, false) FROM uncstm_names;",
        )],
        "the code this statement runs",
        CUSTOM_SETTINGS,
    );
}

#[test]
fn bundled_extensions_apply() {
    // Their scripts call their own routines (some per row) and fire their
    // own triggers: applying each extension succeeds — no statement of
    // theirs leaves a change typedpg reads out of sight. (Off the
    // oracle: the server under test lacks the third-party ones.)
    const EXTENSIONS: &[&str] = &[
        "amcheck",
        "autoinc",
        "bloom",
        "btree_gin",
        "btree_gist",
        "citext",
        "cube",
        "dblink",
        "dict_int",
        "dict_xsyn",
        "earthdistance",
        "file_fdw",
        "fuzzystrmatch",
        "hstore",
        "insert_username",
        "intagg",
        "intarray",
        "isn",
        "lo",
        "ltree",
        "moddatetime",
        "pageinspect",
        "pg_buffercache",
        "pg_cron",
        "pg_freespacemap",
        "pg_jsonschema",
        "pg_prewarm",
        "pg_stat_statements",
        "pg_surgery",
        "pg_trgm",
        "pg_visibility",
        "pg_walinspect",
        "pgcrypto",
        "pgmq",
        "pgrowlocks",
        "pgstattuple",
        "postgis",
        "postgis_raster",
        "postgis_sfcgal",
        "postgis_topology",
        "postgres_fdw",
        "refint",
        "seg",
        "sslinfo",
        "tablefunc",
        "tcn",
        "tsm_system_rows",
        "tsm_system_time",
        "unaccent",
        "uuid-ossp",
        "vector",
        "xml2",
    ];
    for name in EXTENSIONS {
        let mut db = PgCatalog::new().unwrap();
        db.skip_pg_sanity();
        db.apply_sql(&format!("CREATE EXTENSION \"{name}\" CASCADE;"))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

// ─── The CREATE ROLE idioms ────────────────────────────────────────────────

#[test]
fn create_role_idioms_are_certain_absent_and_present() {
    // Both idioms, each run twice: absent, the role is created; present,
    // the handler runs (logging a row) or the branch is skipped — the
    // catalog decides, and the role keeps the attributes of its first
    // creation (not SUPERUSER, however the second block writes it).
    let db = build_db(&[
        (
            "0001.sql",
            "CREATE TABLE idiom_t (id int);
             CREATE TABLE idiom_log (note text);
             DO $$ BEGIN
               CREATE ROLE idiom_a NOLOGIN;
             EXCEPTION WHEN duplicate_object THEN
               INSERT INTO idiom_log VALUES ('a exists');
             END $$;
             DO $$ BEGIN
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'idiom_b') THEN
                 CREATE ROLE idiom_b NOLOGIN;
               END IF;
             END $$;
             GRANT SELECT ON idiom_t TO idiom_a, idiom_b;",
        ),
        (
            "0002.sql",
            "DO $$ BEGIN
               CREATE ROLE idiom_a SUPERUSER;
             EXCEPTION WHEN duplicate_object THEN
               INSERT INTO idiom_log VALUES ('a exists');
             END $$;
             DO $$ BEGIN
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'idiom_b') THEN
                 CREATE ROLE idiom_b SUPERUSER;
               END IF;
             END $$;",
        ),
    ]);
    for role in ["idiom_a", "idiom_b"] {
        assert!(db.role_exists(role), "{role}");
        db.analyze_as("SELECT id FROM idiom_t", role).unwrap();
        // Not a superuser: the second creation never ran.
        assert_denied(&db, role, "INSERT INTO idiom_t VALUES (1)", "idiom_t");
    }
}

#[test]
fn a_duplicate_role_without_a_matching_handler_fails() {
    // `unique_violation` does not catch `duplicate_object` (42710): PG
    // propagates the error, and so does the analyzer.
    let mut db = PgCatalog::new().unwrap();
    db.skip_pg_sanity();
    db.apply_sql("CREATE ROLE idiom_dup;").unwrap();
    let err = db
        .apply_sql(
            "DO $$ BEGIN CREATE ROLE idiom_dup; \
             EXCEPTION WHEN unique_violation THEN NULL; END $$;",
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("role \"idiom_dup\" already exists"),
        "{err}"
    );
}

// ─── C functions that run SQL ──────────────────────────────────────────────

#[test]
fn dblink_exec_fails_the_migration() {
    // `dblink_exec` runs the SQL it is given on another connection —
    // which may be this database: anything may have changed.
    fails_structurally(
        &[
            (
                "0001.sql",
                "CREATE EXTENSION dblink;
                 CREATE ROLE uncdbl_app;
                 CREATE TABLE uncdbl_t (id int);",
            ),
            (
                "0002.sql",
                "SELECT dblink_exec('', 'GRANT SELECT ON uncdbl_t TO uncdbl_app');",
            ),
        ],
        "the code this statement runs",
        ANY_STRUCTURE,
    );
    // From code the migration runs, too.
    fails_structurally(
        &[
            (
                "0001.sql",
                "CREATE EXTENSION dblink;
                 CREATE FUNCTION uncdbl_f() RETURNS void LANGUAGE plpgsql AS $$
                 BEGIN PERFORM dblink_exec('', 'SELECT 1'); END $$;",
            ),
            ("0002.sql", "SELECT uncdbl_f();"),
        ],
        "the code this statement runs",
        ANY_STRUCTURE,
    );
}

#[test]
fn query_to_xml_stays_accepted() {
    // The read-only SPI built-ins run only the query they are given, as a
    // SELECT: no catalog consequence.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE uncxml_t (id int);
         SELECT query_to_xml('SELECT id FROM uncxml_t', true, false, '');",
    )]);
}

// ─── What code out of sight may do ─────────────────────────────────────────

#[test]
fn what_code_out_of_sight_may_do_fails_the_migration() {
    // Each statement runs once per row of a table: on objects only running
    // the code names. One that changes the schema's structure, privileges,
    // owners, trigger states or row security fails the DO block; one that
    // only writes rows, refreshes a view or creates an `ON COMMIT DROP`
    // temporary table leaves the migration to go on.
    let over_rows = |body: &str| {
        format!(
            "DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT name FROM unckind_names LOOP
                 {body}
               END LOOP;
             END $$;"
        )
    };
    const SETUP: &str = "CREATE ROLE unckind_app;
         CREATE TABLE unckind_t (id int);
         CREATE SEQUENCE unckind_t_seq;
         CREATE INDEX unckind_t_idx ON unckind_t (id);
         ALTER TABLE unckind_t ADD CONSTRAINT unckind_c CHECK (id > 0) NOT VALID;
         CREATE MATERIALIZED VIEW unckind_t_mv AS SELECT 1 AS one;
         CREATE TABLE unckind_names (name text);
         INSERT INTO unckind_names VALUES ('unckind_t');";
    for body in [
        "EXECUTE format('CREATE TABLE %I (id int)', r.name);",
        "EXECUTE format('ALTER TABLE %I ADD COLUMN x int', r.name);",
        "EXECUTE format('DROP TABLE %I', r.name);",
        "EXECUTE format('ALTER TABLE %I RENAME TO x', r.name);",
        "EXECUTE format('CREATE INDEX ON %I (id)', r.name);",
        "EXECUTE format('CREATE VIEW %I AS SELECT 1', r.name);",
        "EXECUTE format('CREATE TRIGGER t AFTER INSERT ON %I \
             FOR EACH ROW EXECUTE FUNCTION f()', r.name);",
        "EXECUTE format('CREATE POLICY p ON %I USING (true)', r.name);",
        "EXECUTE format('CREATE EXTENSION %I', r.name);",
        "EXECUTE format('CREATE SCHEMA %I', r.name);",
        "EXECUTE format('CREATE TYPE %I AS (a int)', r.name);",
        "EXECUTE format('CREATE FUNCTION %I() RETURNS int LANGUAGE sql AS ''SELECT 1''', \
             r.name);",
        "EXECUTE format('CREATE TEMP TABLE %I (id int)', r.name);",
        "EXECUTE r.name;",
        // Which constraints are validated decides what later DDL accepts
        // (an incompatible NOT VALID constraint).
        "EXECUTE format('ALTER TABLE %I VALIDATE CONSTRAINT unckind_c', r.name);",
        // Which index clusters the table decides what a later CLUSTER does.
        "EXECUTE format('CLUSTER %I USING unckind_t_idx', r.name);",
        // Without a schema, a lasting table may be dropped.
        "EXECUTE format('DROP TABLE IF EXISTS %I', r.name);",
    ] {
        fails_structurally(
            &[
                ("0001_setup.sql", SETUP),
                ("0002_loop.sql", &over_rows(body)),
            ],
            "this DO block",
            ANY_STRUCTURE,
        );
    }
    for (body, what) in [
        (
            "EXECUTE format('GRANT SELECT ON %I TO unckind_app', r.name);",
            PRIVILEGES,
        ),
        (
            "EXECUTE format('REVOKE SELECT ON %I FROM unckind_app', r.name);",
            PRIVILEGES,
        ),
        (
            "EXECUTE format('ALTER TABLE %I OWNER TO unckind_app', r.name);",
            OWNERS,
        ),
        (
            "EXECUTE format('ALTER TABLE %I DISABLE TRIGGER USER', r.name);",
            TRIGGERS,
        ),
        (
            "EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', r.name);",
            ROW_SECURITY,
        ),
    ] {
        fails_structurally(
            &[
                ("0001_setup.sql", SETUP),
                ("0002_loop.sql", &over_rows(body)),
            ],
            "this DO block",
            what,
        );
    }
    for body in [
        "EXECUTE format('TRUNCATE %I', r.name);",
        "EXECUTE format('INSERT INTO %I VALUES (1)', r.name);",
        "EXECUTE format('UPDATE %I SET id = id + 1', r.name);",
        "EXECUTE format('REFRESH MATERIALIZED VIEW %I', r.name || '_mv');",
        "EXECUTE format('CREATE TEMP TABLE %I (id int) ON COMMIT DROP', r.name);",
        "SET CONSTRAINTS ALL DEFERRED;",
        "EXECUTE format('ALTER SEQUENCE %I RESTART WITH 5', r.name || '_seq');",
        "EXECUTE format('ALTER TABLE %I SET (autovacuum_enabled = false)', r.name);",
        "EXECUTE format('ALTER TABLE %I RESET (autovacuum_enabled)', r.name);",
        "EXECUTE format('REINDEX TABLE %I', r.name);",
        "EXECUTE format('DROP TABLE IF EXISTS pg_temp.%I', r.name);",
    ] {
        build_db(&[
            ("0001_setup.sql", SETUP),
            ("0002_loop.sql", &over_rows(body)),
        ]);
    }
}

// ─── Unknown text pasted into EXECUTE ──────────────────────────────────────

#[test]
fn an_unknown_value_pasted_into_a_quoted_literal_fails_the_migration() {
    // The data closes the literal and the statement: PostgreSQL runs
    // `INSERT INTO names VALUES ('x'); DROP TABLE victim; --')`.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE TABLE victim (a int);
             CREATE TABLE names (n text);
             INSERT INTO names VALUES ('x''); DROP TABLE victim; --');
             DO $$ DECLARE r record; BEGIN FOR r IN SELECT * FROM names LOOP \
             EXECUTE 'INSERT INTO names VALUES (''' || r.n || ''')'; END LOOP; END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn an_unknown_value_pasted_where_a_value_goes_fails_the_migration() {
    // No quotes at all: `INSERT INTO names VALUES (1); DROP TABLE victim; --)`.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE TABLE victim (a int);
             CREATE TABLE names (n text);
             INSERT INTO names VALUES ('1); DROP TABLE victim; --');
             DO $$ DECLARE r record; BEGIN FOR r IN SELECT * FROM names LOOP \
             EXECUTE 'INSERT INTO names VALUES (' || r.n || ')'; END LOOP; END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn an_unknown_value_pasted_where_a_name_would_not_parse_fails_for_any_reason() {
    // The issue's counter-case: refused before because the placeholder
    // name didn't parse there; now because the pasted text may run
    // anything — the same error either way.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE TABLE names (n text);
             INSERT INTO names VALUES ('(''a'')');
             DO $$ DECLARE r record; BEGIN FOR r IN SELECT * FROM names LOOP \
             EXECUTE format('INSERT INTO names VALUES %s', r.n); END LOOP; END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn a_name_pasted_unquoted_in_a_loop_over_rows_fails_the_migration() {
    // A name may hold a `;` and another statement too.
    for execute in [
        "EXECUTE 'TRUNCATE ' || r.name;",
        "EXECUTE format('TRUNCATE %s', r.name);",
    ] {
        fails_structurally(
            &[(
                "0001.sql",
                &format!(
                    "CREATE TABLE uncraw_t (id int);
                     CREATE TABLE uncraw_names (name text);
                     INSERT INTO uncraw_names VALUES ('uncraw_t');
                     DO $$ DECLARE r record; BEGIN
                       FOR r IN SELECT name FROM uncraw_names LOOP {execute} END LOOP;
                     END $$;"
                ),
            )],
            "this DO block",
            ANY_STRUCTURE,
        );
    }
}

#[test]
fn unknown_values_the_code_quotes_itself_stay_accepted() {
    // Quoted by the code — `quote_ident`, `quote_literal`, `%I`, `%L`, even
    // around a concatenation — an unknown value is one name or one value.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE uncq_t (id int);
         CREATE TABLE uncq_names (name text, s text, id int);
         INSERT INTO uncq_names VALUES ('uncq_t', 'uncq', 1);
         CREATE MATERIALIZED VIEW uncq_mv AS SELECT id FROM uncq_t;
         DO $$ DECLARE r record; BEGIN
           FOR r IN SELECT * FROM uncq_names LOOP
             EXECUTE 'INSERT INTO ' || quote_ident(r.name) || ' VALUES (1)';
             EXECUTE format('INSERT INTO %I VALUES (2)', r.name);
             EXECUTE 'REFRESH MATERIALIZED VIEW ' || quote_ident(r.s || '_mv');
             EXECUTE format('REFRESH MATERIALIZED VIEW %I', r.s || '_mv');
             EXECUTE 'UPDATE uncq_t SET id = id + 1 WHERE id = ' || quote_literal(r.id);
             EXECUTE format('UPDATE uncq_t SET id = id + 1 WHERE id = %L', r.id);
           END LOOP;
         END $$;",
    )]);
    db.analyze("SELECT id FROM uncq_t").unwrap();
    db.analyze("SELECT id FROM uncq_mv").unwrap();
}

#[test]
fn a_quoted_value_inside_a_literal_the_code_writes_fails_the_migration() {
    // `quote_ident` leaves a `'` as it is: inside quotes the code writes
    // itself, its text may close the literal — PostgreSQL runs
    // `INSERT INTO names VALUES ('"x'); DROP TABLE victim; --"')`.
    fails_structurally(
        &[(
            "0001.sql",
            "CREATE TABLE victim (a int);
             CREATE TABLE names (n text);
             INSERT INTO names VALUES ('x''); DROP TABLE victim; --');
             DO $$ DECLARE r record; BEGIN FOR r IN SELECT * FROM names LOOP \
             EXECUTE 'INSERT INTO names VALUES (''' || quote_ident(r.n) || ''')'; \
             END LOOP; END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

// ─── Decided only when PG would decide the same ───────────────────────────
//
// What depends on the database's collation, or doesn't run, is unknown, and
// the block is uncertain.

#[test]
fn a_comparison_converts_its_operands_as_postgresql_does() {
    let decided = [
        ("i int := 1", "i = '01'", true),
        ("i int := 1", "i <> '01'", false),
        ("n numeric := 1.50", "n = 1.5", true),
        ("b bool := true", "b = 'yes'", true),
        ("i int := 1", "i IS DISTINCT FROM '01'", false),
        ("i int := 1", "i = '+1'", true),
        ("i int := 1", "i = ' 1'", true),
        ("i int := 1", "i < ' 2'", true),
        ("i int := 1", "i < '02'", true),
        // `"char"` keeps the first byte, `name` the first 63.
        ("x int", "'12'::\"char\" = '13'", true),
        ("x int", "'12'::\"char\" <> '13'", false),
        (
            "x int",
            "'1111111111111111111111111111111111111111111111111111111111111111111111'::name = \
             '1111111111111111111111111111111111111111111111111111111111111111111112'",
            true,
        ),
        // Ordered as `name`, not as integers.
        ("n name := '9'", "n < '10'", false),
        ("x int", "'9'::name < '10'", false),
        // Arithmetic, over what other variables gave.
        (
            "i int := 7; j int := i * 6 / 4",
            "j = 10 AND j % 3 = 1",
            true,
        ),
        (
            "t text := repeat('ab', 2) || 1",
            "length(t) = 5 AND t = 'abab1'",
            true,
        ),
        ("x int", "x > 0", false),
        ("a int[] := '{3,4}'", "a[2] = 4 AND a[3] IS NULL", true),
    ];
    let mut sql = String::new();
    for (i, (decl, cond, _)) in decided.iter().enumerate() {
        sql.push_str(&format!(
            "CREATE TABLE conv_{i} (a int);
             DO $$ DECLARE {decl}; BEGIN
               IF {cond} THEN EXECUTE 'DROP TABLE conv_{i}'; END IF;
             END $$;"
        ));
    }
    let db = build_db(&[("0001.sql", &sql)]);
    for (i, (decl, cond, holds)) in decided.iter().enumerate() {
        let kept = db.analyze(&format!("SELECT a FROM conv_{i}")).is_ok();
        assert_eq!(kept, !holds, "{decl}: {cond}");
    }
}

#[test]
fn a_comparison_the_analyzer_cant_make_leaves_the_block_uncertain() {
    for (p, decl, cond) in [
        // Typed values of different types: PG has no `int = text`.
        ("unc05_int_text", "i int := 1; t text := '1'", "i = t"),
        ("unc05_int_text_ne", "i int := 1; t text := '2'", "i <> t"),
        (
            "unc05_int_text_distinct",
            "i int := 1; t text",
            "i IS DISTINCT FROM t",
        ),
        // Text is ordered by the database's collation.
        ("unc05_lt_varchar", "v varchar(5) := '9'", "v < '10'"),
        ("unc05_lt_concat", "x int", "('' || '9') < '10'"),
    ] {
        fails_structurally(
            &[(
                "0001.sql",
                &format!(
                    "CREATE TABLE {p} (a int);
                     DO $$ DECLARE {decl}; BEGIN
                       IF {cond} THEN EXECUTE 'DROP TABLE {p}'; END IF;
                     END $$;"
                ),
            )],
            "this DO block",
            ANY_STRUCTURE,
        );
    }
}

#[test]
fn comparisons_without_coercion_are_decided() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE unc05_same (a int);
         CREATE TABLE unc05_other (a int);
         CREATE TABLE unc05_text (a int);
         CREATE TABLE unc05_textne (a int);
         CREATE TABLE unc05_varchar (a int);
         CREATE TABLE unc05_same_lit (a int);
         CREATE TABLE unc05_other_lit (a int);
         CREATE TABLE unc05_lt (a int);
         CREATE TABLE unc05_lt_lit (a int);
         DO $$ DECLARE i int := 1; t text := 'a'; v varchar(5) := 'a'; n int := 9; BEGIN
           IF v = 'b' THEN EXECUTE 'DROP TABLE unc05_varchar'; END IF;
           -- A string literal of the integer's own form: '1' is 1, '2' is 2.
           IF i = '1' THEN EXECUTE 'DROP TABLE unc05_same_lit'; END IF;
           IF i = '2' THEN EXECUTE 'DROP TABLE unc05_other_lit'; END IF;
           IF n < 10 THEN EXECUTE 'DROP TABLE unc05_lt'; END IF;
           IF n > '10' THEN EXECUTE 'DROP TABLE unc05_lt_lit'; END IF;
           IF i = 1 THEN EXECUTE 'DROP TABLE unc05_same'; END IF;
           IF i = 2 THEN EXECUTE 'DROP TABLE unc05_other'; END IF;
           IF t = 'b' THEN EXECUTE 'DROP TABLE unc05_text'; END IF;
           IF t <> 'b' THEN EXECUTE 'DROP TABLE unc05_textne'; END IF;
         END $$;",
    )]);
    assert!(db.resolve_table(None, "unc05_same").is_none());
    assert!(db.resolve_table(None, "unc05_other").is_some());
    assert!(db.resolve_table(None, "unc05_text").is_some());
    assert!(db.resolve_table(None, "unc05_textne").is_none());
    assert!(db.resolve_table(None, "unc05_varchar").is_some());
    assert!(db.resolve_table(None, "unc05_same_lit").is_none());
    assert!(db.resolve_table(None, "unc05_other_lit").is_some());
    assert!(db.resolve_table(None, "unc05_lt").is_none());
    assert!(db.resolve_table(None, "unc05_lt_lit").is_some());
}

#[test]
fn a_variable_holds_its_value_converted_to_its_type() {
    let db = build_db(&[(
        "0001.sql",
        "DO $$ DECLARE i int := '01'; BEGIN
           EXECUTE format('CREATE TABLE conv_lz_%s (a int)', i);
           i := '02';
           EXECUTE format('CREATE TABLE conv_lz_%s (a int)', i);
           i := 2.6;
           EXECUTE format('CREATE TABLE conv_lz_%s (a int)', i);
         END $$;
         DO $$ DECLARE t varchar(7) := 'conv_vc   '; BEGIN
           EXECUTE 'CREATE TABLE ' || t || ' (a int)';
         END $$;
         DO $$ DECLARE t name := 'conv_nm'; n numeric(3, 1) := 1.25; BEGIN
           EXECUTE 'CREATE TABLE ' || t || ' (\"' || n || '\" int)';
         END $$;",
    )]);
    for sql in [
        "SELECT a FROM conv_lz_1",
        "SELECT a FROM conv_lz_2",
        "SELECT a FROM conv_lz_3",
        "SELECT a FROM conv_vc",
        "SELECT \"1.3\" FROM conv_nm",
    ] {
        db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for (sql, message) in [
        (
            "DO $$ DECLARE t varchar(2) := 'long'; BEGIN NULL; END $$;",
            "value too long for type character varying(2)",
        ),
        (
            "DO $$ DECLARE d date; BEGIN d := 'x' || 1; END $$;",
            "invalid input syntax for type date: \"x1\"",
        ),
        (
            "DO $$ DECLARE i int := 0; BEGIN i := 1 / i; END $$;",
            "division by zero",
        ),
    ] {
        let err = try_apply(&[("0001.sql", sql)]).unwrap_err().to_string();
        assert!(err.starts_with(message), "{sql}\n  got: {err}");
    }
}

#[test]
fn case_mapping_of_non_ascii_text_is_unknown_not_null() {
    for sql in [
        r#"CREATE TABLE "unc05_äbc" (a int);
           DO $$ BEGIN EXECUTE 'DROP TABLE ' || lower('"UNC05_ÄBC"'); END $$;"#,
        "CREATE TABLE unc05_victim (a int);
         DO $$ BEGIN
           IF lower('Ä') IS NULL THEN EXECUTE 'DROP TABLE unc05_victim'; END IF;
         END $$;",
    ] {
        fails_structurally(&[("0001.sql", sql)], "this DO block", ANY_STRUCTURE);
    }
    // ASCII text is still followed.
    let db = build_db(&[(
        "0001.sql",
        r#"CREATE TABLE "unc05_abc" (a int);
           CREATE TABLE unc05_kept (a int);
           DO $$ BEGIN
             EXECUTE 'DROP TABLE ' || lower('"UNC05_ABC"');
             IF lower('A') IS NULL THEN EXECUTE 'DROP TABLE unc05_kept'; END IF;
           END $$;"#,
    )]);
    assert!(db.resolve_table(None, "unc05_abc").is_none());
    assert!(db.resolve_table(None, "unc05_kept").is_some());
}

#[test]
fn execute_of_a_null_string_fails() {
    for sql in [
        "DO $$ BEGIN EXECUTE NULL; END $$;",
        "DO $$ DECLARE s text; BEGIN EXECUTE s; END $$;",
    ] {
        let err = try_apply(&[("0001.sql", sql)]).unwrap_err();
        assert!(
            matches!(err, DdlError::NullValueNotAllowed(_)),
            "{sql}: {err:?}"
        );
        assert_eq!(err.sqlstate(), Some("22004"));
        assert!(
            err.to_string()
                .starts_with("query string argument of EXECUTE is null"),
            "{err}"
        );
    }
    // A string that may be NULL: the block is uncertain.
    fails_structurally(
        &[(
            "0001.sql",
            "DO $$ BEGIN
               EXECUTE CASE WHEN now() IS NULL THEN NULL
                            ELSE 'CREATE TABLE unc05_maybe_null (a int)' END;
             END $$;",
        )],
        "this DO block",
        ANY_STRUCTURE,
    );
}

#[test]
fn a_handler_around_a_body_that_may_fail_on_data_is_uncertain() {
    // PG: the INSERT violates the key and the handler creates the table;
    // 1 / n divides by zero. The analyzer doesn't follow rows or
    // arithmetic: the handler may run.
    for (setup, body, condition) in [
        (
            "CREATE TABLE unc05_pk (id int PRIMARY KEY); INSERT INTO unc05_pk VALUES (1);",
            "INSERT INTO unc05_pk VALUES (1);",
            "unique_violation",
        ),
        (
            "",
            "DECLARE n int := 0; x int; BEGIN x := 1 / n; END;",
            "division_by_zero",
        ),
        // The division is a declaration's DEFAULT, run on block entry.
        (
            "",
            "DECLARE n int := 0; x int := 1 / n; BEGIN NULL; END;",
            "division_by_zero",
        ),
    ] {
        fails_structurally(
            &[(
                "0001.sql",
                &format!(
                    "{setup}
                     DO $$ BEGIN
                       BEGIN {body}
                       EXCEPTION WHEN {condition} THEN
                         EXECUTE 'CREATE TABLE unc05_handler_ran (a int)';
                       END;
                     END $$;"
                ),
            )],
            "this DO block",
            ANY_STRUCTURE,
        );
    }
    // Neither the body nor the handler changes what typedpg reads.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE unc05_rows (id int PRIMARY KEY);
         DO $$ BEGIN
           BEGIN INSERT INTO unc05_rows VALUES (1);
           EXCEPTION WHEN unique_violation THEN RAISE NOTICE 'already there';
           END;
         END $$;
         CREATE TABLE unc05_after (a int);",
    )]);
    db.analyze("SELECT id FROM unc05_rows").unwrap();
    db.analyze("SELECT a FROM unc05_after").unwrap();
}

#[test]
fn a_user_relation_shadowing_a_catalog_view_leaves_the_block_uncertain() {
    let if_missing = |view: &str, column: &str, name: &str, then: &str| {
        format!(
            "DO $$ BEGIN
               IF NOT EXISTS (SELECT FROM {view} WHERE {column} = '{name}') THEN {then} END IF;
             END $$;"
        )
    };
    // `public` before `pg_catalog`: `pg_roles` is the user's empty table,
    // and PG runs the CREATE ROLE.
    fails_structurally(
        &[(
            "0001.sql",
            &format!(
                "SET search_path = public, pg_catalog;
                 CREATE ROLE unc05_shadow;
                 CREATE TABLE pg_roles (rolname text);
                 {}",
                if_missing(
                    "pg_roles",
                    "rolname",
                    "unc05_shadow",
                    "CREATE ROLE unc05_shadow;"
                )
            ),
        )],
        "this DO block",
        ROLES,
    );
    // A temporary table comes before `pg_catalog` in any path.
    fails_structurally(
        &[(
            "0001.sql",
            &format!(
                "CREATE ROLE unc05_shadow_tmp;
                 CREATE TEMP TABLE pg_roles (rolname text);
                 {}",
                if_missing(
                    "pg_roles",
                    "rolname",
                    "unc05_shadow_tmp",
                    "CREATE ROLE unc05_shadow_tmp;"
                )
            ),
        )],
        "this DO block",
        ROLES,
    );
    for (view, column, then, what) in [
        (
            "pg_authid",
            "rolname",
            "CREATE ROLE unc05_shadow_authid;",
            ROLES,
        ),
        (
            "pg_user",
            "usename",
            "CREATE ROLE unc05_shadow_user;",
            ROLES,
        ),
    ] {
        fails_structurally(
            &[(
                "0001.sql",
                &format!(
                    "SET search_path = public, pg_catalog;
                     CREATE TABLE {view} ({column} name);
                     {}",
                    if_missing(view, column, "unc05_absent", then)
                ),
            )],
            "this DO block",
            what,
        );
    }
    for (view, column, columns) in [
        ("pg_extension", "extname", "extname name"),
        ("pg_publication", "pubname", "pubname name"),
        (
            "pg_publication_tables",
            "pubname",
            "pubname name, schemaname name, tablename name",
        ),
    ] {
        fails_structurally(
            &[(
                "0001.sql",
                &format!(
                    "SET search_path = public, pg_catalog;
                     CREATE TABLE {view} ({columns});
                     {}",
                    if_missing(
                        view,
                        column,
                        "unc05_absent",
                        "EXECUTE 'CREATE TABLE unc05_shadowed (a int)';"
                    )
                ),
            )],
            "this DO block",
            ANY_STRUCTURE,
        );
    }
}

#[test]
fn role_creation_idioms_stay_decided_exactly() {
    // The default search path: `pg_roles` is the catalog's.
    let db = build_db(&[(
        "0001.sql",
        "CREATE ROLE unc05_present;
         DO $$ BEGIN
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'unc05_present') THEN
             CREATE ROLE unc05_present;
           END IF;
           IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'unc05_absent_role') THEN
             CREATE ROLE unc05_absent_role;
           END IF;
         END $$;
         DO $$ BEGIN CREATE ROLE unc05_handled;
         EXCEPTION WHEN duplicate_object THEN
           EXECUTE 'CREATE TABLE unc05_dup_first (a int)';
         END $$;
         DO $$ BEGIN CREATE ROLE unc05_handled;
         EXCEPTION WHEN duplicate_object THEN
           EXECUTE 'CREATE TABLE unc05_dup_second (a int)';
         END $$;",
    )]);
    assert!(db.role_exists("unc05_present"));
    assert!(db.role_exists("unc05_absent_role"));
    assert!(db.role_exists("unc05_handled"));
    // The handler ran only once the role existed.
    assert!(db.resolve_table(None, "unc05_dup_first").is_none());
    db.analyze("SELECT a FROM unc05_dup_second").unwrap();
}

// ─── Blocks followed to their end ─────────────────────────────────────────

#[test]
fn a_do_block_over_known_values_is_followed_to_its_end() {
    let db = build_db(&[(
        "0001.sql",
        "DO $$
         DECLARE
           i int := 1;
           total int := 0;
           prefix text := upper('W') || 'k_';
           names text[] := string_to_array('a,b,c', ',');
           name text;
           row record;
         BEGIN
           -- Arithmetic, and a loop on what it gives.
           FOR k IN 1 .. 3 * 4 BY 3 LOOP
             total := total + k * k;
             i := k + 3;
             CONTINUE WHEN i % 2 = 0;
             EXECUTE format('CREATE TABLE %I (a int)', lower(prefix) || lpad(i::text, 3, '0'));
           END LOOP;
           EXECUTE 'CREATE TABLE sum_' || total || ' (a int)';
           FOR k IN REVERSE i - 5 .. -100 BY 5 LOOP
             EXIT WHEN k < 0;
             EXECUTE format('CREATE TABLE down_%s (a int)', k);
           END LOOP;
           -- Text and arrays.
           FOR n IN 1 .. array_length(ARRAY[1, 2, 3], 1) - 3 LOOP
             EXECUTE 'CREATE TABLE never (a int)';
           END LOOP;
           FOREACH name IN ARRAY names || ARRAY[replace('x-y', '-', '_')] LOOP
             EXECUTE format('CREATE TABLE %-5s (%I int)', name, substr(name || 'col', 1, 4));
           END LOOP;
           FOR row IN SELECT * FROM (VALUES (1, 'one'), (2, 'two')) v (n, word) LOOP
             IF row.n * 10 IN (10, 11) THEN
               EXECUTE 'CREATE TABLE ten_' || row.word || ' (a int)';
             ELSE
               EXECUTE 'CREATE TABLE other_' || row.word || ' (a int)';
             END IF;
           END LOOP;
           IF prefix LIKE 'W%' AND length(names[2]) = 1 THEN
             EXECUTE concat_ws(' ', 'CREATE TABLE', 'done', '(a int)');
           END IF;
         END $$;",
    )]);
    for sql in [
        "SELECT a FROM wk_007",
        "SELECT a FROM wk_013",
        "SELECT a FROM sum_166",
        "SELECT a FROM down_8",
        "SELECT a FROM down_3",
        "SELECT acol FROM a",
        "SELECT ccol FROM c",
        "SELECT x_yc FROM x_y",
        "SELECT a FROM ten_one",
        "SELECT a FROM other_two",
        "SELECT a FROM done",
    ] {
        db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for sql in ["SELECT a FROM never", "SELECT a FROM wk_004"] {
        assert!(db.analyze(sql).is_err(), "{sql}");
    }
}

#[test]
fn a_constant_part_of_an_expression_fails_whatever_the_variables_are() {
    // exec_eval_simple_expr plans it for any value of its variables: the
    // division by zero is folded, and fails, even behind a FALSE.
    for body in [
        "IF v > 0 AND 1 / 0 = 1 THEN NULL; END IF;",
        "v := CASE WHEN v = 0 THEN 5 ELSE 1 / 0 END;",
        "v := coalesce(v, 1 / 0);",
    ] {
        let sql = format!("DO $$ DECLARE v int := 0; BEGIN {body} END $$;");
        let err = try_apply(&[("0001.sql", &sql)])
            .expect_err(&sql)
            .to_string();
        assert!(err.starts_with("division by zero"), "{sql}\n  got: {err}");
    }
    // One of the variable's own is evaluated only where it runs.
    let db = build_db(&[(
        "0001.sql",
        "DO $$ DECLARE v int := 0; BEGIN
           IF v > 0 AND 1 / v = 1 THEN NULL; ELSE CREATE TABLE lazy (a int); END IF;
           v := CASE WHEN v = 0 THEN 5 ELSE 1 / v END;
           EXECUTE 'CREATE TABLE lazy_' || v || ' (a int)';
         END $$;",
    )]);
    db.analyze("SELECT a FROM lazy").unwrap();
    db.analyze("SELECT a FROM lazy_5").unwrap();
    // A handler catches the others.
    let db = build_db(&[(
        "0001.sql",
        "DO $$ DECLARE v int := 0; BEGIN
           v := 1 / v;
         EXCEPTION WHEN OTHERS THEN CREATE TABLE caught (a int);
         END $$;",
    )]);
    db.analyze("SELECT a FROM caught").unwrap();
}

#[test]
fn an_expression_that_is_not_simple_fails_only_where_it_is_evaluated() {
    // It isn't simple (exec_simple_check_plan): the plan cache plans it for the
    // variables' values.
    for (name, body) in [
        (
            "sub_if",
            "IF (SELECT v > 0 AND 1 / 0 = 1) THEN NULL; END IF;",
        ),
        (
            "sub_assign",
            "v := (SELECT CASE WHEN v = 0 THEN 5 ELSE 1 / 0 END);",
        ),
        (
            "sub_exists",
            "IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'sub_nobody')
                OR (v > 0 AND 1 / 0 = 1) THEN NULL; END IF;",
        ),
        // Nor is one with an aggregate or a window function.
        (
            "aggregate_if",
            "IF v > 0 AND 1 / 0 = 1 AND count(*) > 0 THEN NULL; END IF;",
        ),
        (
            "window_if",
            "IF v > 0 AND 1 / 0 = 1 AND row_number() OVER () > 0 THEN NULL; END IF;",
        ),
    ] {
        let sql =
            format!("DO $$ DECLARE v int := 0; BEGIN {body} CREATE TABLE {name} (a int); END $$;");
        let db = build_db(&[("0001.sql", &sql)]);
        db.analyze(&format!("SELECT a FROM {name}")).unwrap();
    }
}

#[test]
fn a_not_null_variable_takes_no_null() {
    for sql in [
        "DO $$ DECLARE v int NOT NULL := 1; BEGIN v := NULL; END $$;",
        "DO $$ DECLARE v text NOT NULL := 'a'; BEGIN v := nullif(v, 'a'); END $$;",
        "DO $$ DECLARE v int NOT NULL := nullif(1, 1); BEGIN NULL; END $$;",
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql).to_string();
        assert!(
            err.starts_with("null value cannot be assigned to variable \"v\" declared NOT NULL"),
            "{sql}\n  got: {err}"
        );
    }
}

#[test]
fn a_do_block_reading_data_stays_uncertain() {
    for body in [
        "SELECT count(*) INTO n FROM t; EXECUTE 'CREATE TABLE t_' || n || ' (a int)';",
        "n := (SELECT max(a) FROM t) + 1; EXECUTE 'CREATE TABLE t_' || n || ' (a int)';",
        // More iterations than the analyzer runs.
        "n := 0; FOR i IN 1..900 LOOP FOR j IN 1..900 LOOP n := n + j; END LOOP; END LOOP;
         EXECUTE 'CREATE TABLE t_' || n || ' (a int)';",
        "n := random() * 10; WHILE n > 0 LOOP n := n - 1; EXECUTE 'DROP TABLE t'; END LOOP;",
        // Not followed, whatever is known.
        "n := 1; WHILE n > 0 LOOP n := n - 1; EXECUTE 'CREATE TABLE t_' || n || ' (a int)'; END LOOP;",
        "n := 1; LOOP EXIT WHEN n = 0; n := n - 1; EXECUTE 'CREATE TABLE t_' || n || ' (a int)'; END LOOP;",
        "n := 1; CASE n WHEN 1 THEN EXECUTE 'CREATE TABLE t_' || n || ' (a int)'; END CASE;",
    ] {
        fails_structurally(
            &[(
                "0001.sql",
                &format!(
                    "CREATE TABLE t (a int); INSERT INTO t VALUES (1);
                     DO $$ DECLARE n int; BEGIN {body} END $$;"
                ),
            )],
            "this DO block",
            ANY_STRUCTURE,
        );
    }
}
