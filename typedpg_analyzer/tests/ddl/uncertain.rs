//! `DO` blocks whose effect depends on what the analyzer can't know: what
//! they may change becomes uncertain, and nothing reported afterwards may
//! depend on it (`ddl::uncertain`). Under `pg_sanity` the oracles compare
//! everything that stays known, and accept PostgreSQL's state wherever the
//! catalog is uncertain.

use crate::common::*;

/// The relation `name` in `public`.
fn relation(db: &PgCatalog, name: &str) -> typedpg_analyzer::PgClassOid {
    db.resolve_table(Some("public"), name).unwrap().oid
}

#[test]
fn a_grant_in_a_loop_over_rows_makes_the_grantees_privileges_uncertain() {
    // The loop reads a table: which relations it grants on isn't known, but
    // the grantee is. A query the grant may allow is not denied; another
    // role's privileges stay certain.
    let db = build_db(&[(
        "0001.sql",
        "CREATE ROLE unc_loop_app;
         CREATE ROLE unc_loop_other;
         CREATE TABLE unc_loop_t (id int);
         CREATE TABLE unc_loop_names (name text);
         DO $$
         DECLARE r record;
         BEGIN
           FOR r IN SELECT name FROM unc_loop_names LOOP
             EXECUTE format('GRANT SELECT ON %I TO unc_loop_app', r.name);
           END LOOP;
         END $$;",
    )]);
    db.analyze_as("SELECT id FROM unc_loop_t", "unc_loop_app")
        .unwrap();
    let err = db
        .analyze_as("SELECT id FROM unc_loop_t", "unc_loop_other")
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("permission denied for table unc_loop_t"),
        "{err}"
    );
}

#[test]
fn a_revoke_in_a_loop_over_rows_keeps_the_privileges_it_may_take() {
    // A REVOKE that may run can only take privileges away: nothing is
    // denied because of it (PG, whose loop reads no row, keeps the grant).
    let db = build_db(&[(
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
    )]);
    db.analyze_as("SELECT id FROM unc_revoke_t", "unc_revoke_app")
        .unwrap();
}

#[test]
fn a_membership_granted_to_any_role_may_give_its_privileges_to_every_role() {
    // `GRANT grp TO %I` over a table's rows: any role may now be a member of
    // the group, so what the group may do, any role may.
    let db = build_db(&[(
        "0001.sql",
        "CREATE ROLE unc_member_grp;
         CREATE ROLE unc_member_app;
         CREATE TABLE unc_member_t (id int);
         CREATE TABLE unc_member_u (id int);
         CREATE TABLE unc_member_machines (db_role text);
         GRANT SELECT ON unc_member_t TO unc_member_grp;
         DO $$
         DECLARE m record;
         BEGIN
           FOR m IN SELECT db_role FROM unc_member_machines LOOP
             EXECUTE format('GRANT unc_member_grp TO %I', m.db_role);
           END LOOP;
         END $$;",
    )]);
    db.analyze_as("SELECT id FROM unc_member_t", "unc_member_app")
        .unwrap();
    // What the group can't do stays denied.
    let err = db
        .analyze_as("SELECT id FROM unc_member_u", "unc_member_app")
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("permission denied for table unc_member_u"),
        "{err}"
    );
}

#[test]
fn privileges_moved_from_the_catalog_reach_the_new_group() {
    // The shape of a migration moving a group's privileges to another one,
    // read from the catalog (`aclexplode`): the outer loop over constants
    // runs, its `CONTINUE WHEN` is decided from the roles the catalog
    // holds, and the loops over the catalog leave the new group's
    // privileges uncertain (granted) and the old one's (revoked). The
    // schema's grant and revoke are certain.
    let db = build_db(&[
        (
            "0001.sql",
            "CREATE ROLE unc_move_old;
             CREATE ROLE unc_move_new;
             CREATE ROLE unc_move_bystander;
             CREATE TABLE unc_move_t (id int, secret text);
             CREATE TABLE unc_move_u (id int);
             GRANT SELECT ON unc_move_t TO unc_move_old;
             GRANT UPDATE (id) ON unc_move_t TO unc_move_old;",
        ),
        (
            "0002.sql",
            "DO $$
             DECLARE
               pair   record;
               grant_ record;
             BEGIN
               FOR pair IN SELECT * FROM (VALUES ('unc_move_old', 'unc_move_new'),
                                                 ('unc_move_gone', 'unc_move_never'))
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
                 FOR grant_ IN
                   SELECT c.oid::regclass::text AS object, quote_ident(t.attname) AS col,
                          a.privilege_type AS privilege
                     FROM pg_class AS c
                     JOIN pg_attribute AS t
                       ON t.attrelid = c.oid AND t.attnum > 0 AND NOT t.attisdropped,
                          aclexplode(t.attacl) AS a
                    WHERE c.relnamespace = 'public'::regnamespace
                      AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = pair.old)
                 LOOP
                   EXECUTE format('GRANT %s (%s) ON %s TO %I', grant_.privilege, grant_.col,
                                  grant_.object, pair.new);
                   EXECUTE format('REVOKE %s (%s) ON %s FROM %I', grant_.privilege,
                                  grant_.col, grant_.object, pair.old);
                 END LOOP;
                 EXECUTE format('GRANT USAGE ON SCHEMA public TO %I', pair.new);
                 EXECUTE format('REVOKE USAGE ON SCHEMA public FROM %I', pair.old);
               END LOOP;
             END $$;",
        ),
    ]);
    // Before, the block left the catalog as it was: the new group was
    // denied what PG lets it do.
    db.analyze_as("SELECT id, secret FROM unc_move_t", "unc_move_new")
        .unwrap();
    db.analyze_as("UPDATE unc_move_t SET id = 1", "unc_move_new")
        .unwrap();
    // A role the block never names keeps its certain privileges.
    let err = db
        .analyze_as("SELECT id FROM unc_move_t", "unc_move_bystander")
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("permission denied for table unc_move_t"),
        "{err}"
    );
    // The iteration for a role that doesn't exist was skipped: nothing was
    // granted to `unc_move_never` (which `GRANT` would have refused).
    assert!(!db.role_exists("unc_move_never"));
}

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
fn statements_after_an_undecidable_if_still_run() {
    // The condition reads a table: the IF is uncertain (its branch may
    // grant), what follows it certainly runs.
    let db = build_db(&[(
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
    )]);
    db.analyze("SELECT id FROM unc_after_u").unwrap();
    db.analyze_as("SELECT id FROM unc_after_t", "unc_after_app")
        .unwrap();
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
fn triggers_toggled_over_unknown_tables_stay_defined() {
    // `ALTER TABLE %I DISABLE TRIGGER USER` over tables a query picked:
    // which triggers fire is uncertain, nothing else.
    let db = build_db(&[(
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
         END $$;
         CREATE TABLE unc_trig_after (id int);",
    )]);
    db.analyze("SELECT id FROM unc_trig_after").unwrap();
}

// ─── What an uncertain grant reaches (#329) ─────────────────────────────────

/// A loop copying the table privileges of `{p}_old` to `{p}_new`, read
/// from the catalog: what it grants, and on what, is uncertain.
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

/// A loop making the roles a table names members of `{p}_new`: who is a
/// member is uncertain.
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

/// The tables and roles of the #329 migrations that exist before the
/// loops run: `{p}_machines`, `{p}_early_hits`, the groups, and
/// `{p}_early`, a role that can read `{p}_early_hits`. (Not through a
/// predefined role like `pg_read_all_data`: that role existed when the
/// loops ran, so they may have made it a member of the group.)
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

#[track_caller]
fn assert_denied(db: &PgCatalog, role: &str, sql: &str, table: &str) {
    let err = db.analyze_as(sql, role).unwrap_err();
    assert!(
        err.to_string()
            .starts_with(&format!("permission denied for table {table}")),
        "{role} running {sql}: {err}"
    );
}

#[test]
fn grants_and_members_a_loop_may_add_reach_no_later_table_or_role() {
    // The reproduction of #329: the loops ran before `hits` and the
    // analysis role existed, so they can't have granted anything on that
    // table, nor made that role a member of the group.
    let p = "unc329a";
    let db = build_db(&[
        (
            "0001.sql",
            &format!(
                "CREATE TABLE {p}_machines (db_role text);
                 CREATE ROLE {p}_old NOLOGIN;
                 GRANT SELECT ON {p}_machines TO {p}_old;"
            ),
        ),
        (
            "0002.sql",
            &format!(
                "CREATE ROLE {p}_new NOLOGIN;\n{}\n{}",
                copy_grants(p),
                add_members(p)
            ),
        ),
        (
            "0003.sql",
            &format!("CREATE TABLE {p}_hits (key text NOT NULL, until timestamptz NOT NULL);"),
        ),
        (
            "9000_roles.sql",
            &format!(
                "CREATE ROLE {p}_owner;
                 GRANT pg_read_all_data TO {p}_owner;
                 CREATE ROLE {p}_other;
                 GRANT pg_read_all_data TO {p}_other;"
            ),
        ),
    ]);
    let hits = format!("{p}_hits");
    let delete = format!("DELETE FROM {hits} WHERE key = $1");
    assert_denied(&db, &format!("{p}_other"), &delete, &hits);
    assert_denied(&db, &format!("{p}_owner"), &delete, &hits);
    // What the role can read stays readable.
    db.analyze_as(&format!("SELECT key FROM {hits}"), &format!("{p}_other"))
        .unwrap();
}

#[test]
fn an_uncertain_grant_reaches_the_tables_and_roles_that_existed_then() {
    let p = "unc329b";
    let db = build_db(&[
        ("0001.sql", &before_the_loops(p)),
        (
            "0002.sql",
            &format!("{}\n{}", copy_grants(p), add_members(p)),
        ),
        (
            "0003.sql",
            &format!(
                "CREATE TABLE {p}_late_hits (key text NOT NULL);
                 GRANT SELECT ON {p}_late_hits TO {p}_early;
                 CREATE ROLE {p}_late;
                 GRANT SELECT ON {p}_early_hits, {p}_late_hits TO {p}_late;
                 CREATE ROLE {p}_late_reader;
                 GRANT pg_read_all_data TO {p}_late_reader;"
            ),
        ),
    ]);
    let (early, late) = (format!("{p}_early"), format!("{p}_late"));
    let delete = |table: &str| format!("DELETE FROM {p}_{table} WHERE key = $1");
    // The early role may be a member of the group, which may delete from
    // the early table: soundness keeps that allowed.
    db.analyze_as(&delete("early_hits"), &early).unwrap();
    // Nothing reaches the table created afterwards…
    assert_denied(&db, &early, &delete("late_hits"), &format!("{p}_late_hits"));
    // …nor the role created afterwards.
    assert_denied(
        &db,
        &late,
        &delete("early_hits"),
        &format!("{p}_early_hits"),
    );
    assert_denied(&db, &late, &delete("late_hits"), &format!("{p}_late_hits"));
    // But a role that existed may have been made a member, and a later
    // role holding its privileges gets what it may have.
    db.analyze_as(&delete("early_hits"), &format!("{p}_late_reader"))
        .unwrap();
}

#[test]
fn either_loop_alone_grants_nothing_a_role_can_use() {
    // Without the members the group's privileges reach nobody; without
    // the privileges the members gain nothing.
    let p = "unc329c";
    let early = format!("{p}_early");
    let delete = format!("DELETE FROM {p}_early_hits WHERE key = $1");
    let table = format!("{p}_early_hits");
    for loop_ in [copy_grants(p), add_members(p)] {
        let db = build_db(&[("0001.sql", &before_the_loops(p)), ("0002.sql", &loop_)]);
        assert_denied(&db, &early, &delete, &table);
    }
}

#[test]
fn a_certain_revoke_settles_what_a_loop_may_have_granted() {
    // A superuser's REVOKE after the loops takes whatever they granted as a
    // superuser: the membership, or the group's privileges on every table.
    let p = "unc329d";
    let early = format!("{p}_early");
    let delete = format!("DELETE FROM {p}_early_hits WHERE key = $1");
    let table = format!("{p}_early_hits");
    for revoke in [
        format!("REVOKE {p}_new FROM {p}_early;"),
        format!("REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {p}_new;"),
    ] {
        let db = build_db(&[
            ("0001.sql", &before_the_loops(p)),
            (
                "0002.sql",
                &format!("{}\n{}", copy_grants(p), add_members(p)),
            ),
            ("0003.sql", &revoke),
        ]);
        assert_denied(&db, &early, &delete, &table);
    }
    // A REVOKE of only the grant option leaves the privileges uncertain.
    let db = build_db(&[
        ("0001.sql", &before_the_loops(p)),
        (
            "0002.sql",
            &format!("{}\n{}", copy_grants(p), add_members(p)),
        ),
        (
            "0003.sql",
            &format!("REVOKE GRANT OPTION FOR ALL ON ALL TABLES IN SCHEMA public FROM {p}_new;"),
        ),
    ]);
    db.analyze_as(&delete, &early).unwrap();
}

#[test]
fn a_revoke_leaves_what_a_loop_granted_as_another_grantor() {
    // The loops ran as a role that isn't a superuser: their grants are
    // recorded as that role's, which a superuser's REVOKE doesn't take.
    let p = "unc329e";
    let early = format!("{p}_early");
    let delete = format!("DELETE FROM {p}_early_hits WHERE key = $1");
    let setup = format!(
        "{}
         CREATE ROLE {p}_adm;
         GRANT SELECT ON {p}_machines TO {p}_adm;
         GRANT {p}_new TO {p}_adm WITH ADMIN OPTION;
         GRANT DELETE ON {p}_early_hits TO {p}_new;",
        before_the_loops(p)
    );
    let db = build_db(&[
        ("0001.sql", &setup),
        (
            "0002.sql",
            &format!(
                "SET ROLE {p}_adm;\n{}\nRESET ROLE;\nREVOKE {p}_new FROM {p}_early;",
                add_members(p)
            ),
        ),
    ]);
    db.analyze_as(&delete, &early).unwrap();
    // The roles live in the mirror's cluster: drop them before the next
    // case creates them again.
    drop(db);
    // The same for privileges: the role granted what it holds the grant
    // option of, as itself (and nothing of what it only holds).
    let setup = format!(
        "{}
         CREATE ROLE {p}_adm;
         GRANT SELECT ON {p}_machines TO {p}_adm;
         GRANT DELETE ON {p}_early_hits TO {p}_adm WITH GRANT OPTION;
         GRANT {p}_new TO {p}_early;",
        before_the_loops(p)
    );
    let db = build_db(&[
        ("0001.sql", &setup),
        (
            "0002.sql",
            &format!(
                "SET ROLE {p}_adm;\n{}\nRESET ROLE;
                 REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {p}_new;",
                copy_grants(p)
            ),
        ),
    ]);
    db.analyze_as(&delete, &early).unwrap();
    drop(db);
    // A grant to PUBLIC reaches every role, and a REVOKE from one role
    // doesn't take it.
    let db = build_db(&[
        ("0001.sql", &before_the_loops(p)),
        (
            "0002.sql",
            &format!(
                "DO $$
                 DECLARE m record;
                 BEGIN
                   FOR m IN SELECT db_role FROM {p}_machines LOOP
                     EXECUTE format('GRANT DELETE ON %I TO PUBLIC', m.db_role);
                   END LOOP;
                 END $$;
                 REVOKE ALL ON {p}_early_hits FROM {p}_early;
                 GRANT SELECT ON {p}_early_hits TO {p}_early;"
            ),
        ),
    ]);
    db.analyze_as(&delete, &early).unwrap();
}

#[test]
fn what_a_loop_may_have_granted_follows_a_renamed_role() {
    // The loop may have granted the group SELECT (PG's does); renamed
    // afterwards, the group keeps it, and so does its member.
    let p = "unc329f";
    let db = build_db(&[
        ("0001.sql", &before_the_loops(p)),
        (
            "0002.sql",
            &format!(
                "{}
                 CREATE ROLE {p}_member;
                 GRANT {p}_new TO {p}_member;
                 ALTER ROLE {p}_new RENAME TO {p}_renamed;",
                copy_grants(p)
            ),
        ),
    ]);
    db.analyze_as(
        &format!("SELECT db_role FROM {p}_machines"),
        &format!("{p}_member"),
    )
    .unwrap();
}

#[test]
fn a_role_created_after_a_loop_altering_roles_keeps_its_attributes() {
    // The loop may have made any role then existing a superuser; one
    // created afterwards is what its CREATE ROLE says.
    let p = "unc329g";
    let db = build_db(&[
        (
            "0001.sql",
            &format!(
                "CREATE TABLE {p}_t (k text);
                 CREATE TABLE {p}_names (name text);
                 DO $$
                 DECLARE r record;
                 BEGIN
                   FOR r IN SELECT name FROM {p}_names LOOP
                     EXECUTE format('ALTER ROLE %I SUPERUSER', r.name);
                   END LOOP;
                 END $$;"
            ),
        ),
        ("0002.sql", &format!("CREATE ROLE {p}_late;")),
    ]);
    assert_denied(
        &db,
        &format!("{p}_late"),
        &format!("DELETE FROM {p}_t"),
        &format!("{p}_t"),
    );
}

/// A loop over the names `{p}_names` holds, running `body` with the name in
/// `r.name`.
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

#[test]
fn a_grant_that_may_be_to_public_reaches_roles_created_later() {
    // PUBLIC is every role, whenever created: the role stamp doesn't cut a
    // grant whose grantee may be PUBLIC (`TO PUBLIC`, or `%I` of 'public',
    // which parses as PUBLIC), nor default privileges granted that way.
    let cases = [
        (
            "unc329h",
            "'unc329h_t'",
            "EXECUTE format('GRANT DELETE ON %I TO PUBLIC', r.name);",
            false,
        ),
        (
            "unc329i",
            "'public'",
            "EXECUTE format('GRANT DELETE ON unc329i_t TO %I', r.name);",
            false,
        ),
        (
            "unc329j",
            "'public'",
            "EXECUTE format('ALTER DEFAULT PRIVILEGES GRANT DELETE ON TABLES TO %I', r.name);",
            true,
        ),
    ];
    for (p, name, body, table_later) in cases {
        let table = format!("CREATE TABLE {p}_t (k text);");
        let (before, after) = if table_later {
            (String::new(), table)
        } else {
            (table, String::new())
        };
        let db = build_db(&[
            (
                "0001.sql",
                &format!(
                    "{before}
                     CREATE TABLE {p}_names (name text);
                     INSERT INTO {p}_names VALUES ({name});
                     {}",
                    over_names(p, body)
                ),
            ),
            ("0002.sql", &format!("{after}\nCREATE ROLE {p}_late;")),
        ]);
        db.analyze_as(&format!("DELETE FROM {p}_t"), &format!("{p}_late"))
            .unwrap();
    }
}

#[test]
fn a_certain_grant_settles_nothing_an_uncertain_one_of_another_grantor_did() {
    // The certain grant is revoked again, by its own grantor: the uncertain
    // one, recorded under another grantor, may remain.
    let setup = |p: &str| {
        format!(
            "CREATE TABLE {p}_hits (key text);
             CREATE TABLE {p}_machines (db_role text);
             INSERT INTO {p}_machines VALUES ('{p}_early');
             CREATE ROLE {p}_early;
             CREATE ROLE {p}_adm;
             GRANT SELECT ON {p}_machines TO {p}_adm;
             GRANT DELETE ON {p}_hits TO {p}_adm WITH GRANT OPTION;"
        )
    };
    let loop_ = |p: &str, grantee: &str| {
        format!(
            "DO $$
             DECLARE m record;
             BEGIN
               FOR m IN SELECT db_role FROM {p}_machines LOOP
                 EXECUTE format('GRANT DELETE ON {p}_hits TO %I', {grantee});
               END LOOP;
             END $$;"
        )
    };
    // The loop grants as `adm`; the superuser grants and revokes its own.
    let p = "unc329k";
    let db = build_db(&[
        ("0001.sql", &setup(p)),
        (
            "0002.sql",
            &format!(
                "SET ROLE {p}_adm;\n{}\nRESET ROLE;
                 GRANT DELETE ON {p}_hits TO {p}_early;
                 REVOKE DELETE ON {p}_hits FROM {p}_early;",
                loop_(p, "m.db_role")
            ),
        ),
    ]);
    db.analyze_as(&format!("DELETE FROM {p}_hits"), &format!("{p}_early"))
        .unwrap();
    // The loop grants as the owner; `adm` grants and revokes its own.
    let p = "unc329l";
    let db = build_db(&[
        ("0001.sql", &setup(p)),
        (
            "0002.sql",
            &format!(
                "{}
                 SET ROLE {p}_adm;
                 GRANT DELETE ON {p}_hits TO {p}_early;
                 REVOKE DELETE ON {p}_hits FROM {p}_early;
                 RESET ROLE;",
                loop_(p, &format!("'{p}_early'"))
            ),
        ),
    ]);
    db.analyze_as(&format!("DELETE FROM {p}_hits"), &format!("{p}_early"))
        .unwrap();
}

#[test]
fn objects_created_later_take_the_owner_an_uncertain_change_may_have_set() {
    // A serial column's sequence, created after the loop, is owned by the
    // table's owner — whoever the loop may have made that.
    let p = "unc329m";
    let db = build_db(&[
        (
            "0001.sql",
            &format!(
                "CREATE TABLE {p}_t (k text);
                 CREATE ROLE {p}_x;
                 CREATE TABLE {p}_names (name text);
                 INSERT INTO {p}_names VALUES ('{p}_x');
                 {}",
                over_names(
                    p,
                    &format!("EXECUTE format('ALTER TABLE {p}_t OWNER TO %I', r.name);")
                )
            ),
        ),
        (
            "0002.sql",
            &format!("ALTER TABLE {p}_t ADD COLUMN id serial;"),
        ),
    ]);
    db.analyze_as(
        &format!("SELECT nextval('{p}_t_id_seq')"),
        &format!("{p}_x"),
    )
    .unwrap();
}

#[test]
fn a_role_a_loop_may_have_created_may_exist_before_it_is_created_again() {
    // `CREATE ROLE` whose duplicate error a handler swallows: the role may
    // be the one the loop created, a member of the group (or a superuser).
    for (p, options) in [("unc329n", "IN ROLE unc329n_g"), ("unc329o", "SUPERUSER")] {
        let db = build_db(&[
            (
                "0001.sql",
                &format!(
                    "CREATE TABLE {p}_t (k text);
                     CREATE ROLE {p}_g;
                     GRANT DELETE ON {p}_t TO {p}_g;
                     CREATE TABLE {p}_names (name text);
                     INSERT INTO {p}_names VALUES ('{p}_app');
                     {}",
                    over_names(
                        p,
                        &format!("EXECUTE format('CREATE ROLE %I {options}', r.name);")
                    )
                ),
            ),
            (
                "0002.sql",
                &format!(
                    "DO $$
                     BEGIN
                       CREATE ROLE {p}_app;
                     EXCEPTION WHEN duplicate_object THEN NULL;
                     END $$;"
                ),
            ),
        ]);
        db.analyze_as(&format!("DELETE FROM {p}_t"), &format!("{p}_app"))
            .unwrap();
    }
}

#[test]
fn a_revoke_from_public_that_may_be_rolled_back_keeps_reaching_later_roles() {
    // The block's subtransaction may roll back (here it does: the loop
    // divides by zero), and with it a REVOKE of what PUBLIC holds — a
    // plain one, or a CASCADE taking what a grantee passed on to PUBLIC.
    // PUBLIC's grant then reaches every role: one that existed before the
    // block, and one created afterwards.
    for (p, setup, revoke) in [
        (
            "unc329p",
            "GRANT DELETE ON unc329p_t TO PUBLIC;",
            "REVOKE DELETE ON unc329p_t FROM PUBLIC;",
        ),
        (
            "unc329q",
            "CREATE ROLE unc329q_g;
             GRANT DELETE ON unc329q_t TO unc329q_g WITH GRANT OPTION;
             SET ROLE unc329q_g;
             GRANT DELETE ON unc329q_t TO PUBLIC;
             RESET ROLE;",
            "REVOKE GRANT OPTION FOR DELETE ON unc329q_t FROM unc329q_g CASCADE;",
        ),
    ] {
        let db = build_db(&[
            (
                "0001.sql",
                &format!(
                    "CREATE TABLE {p}_t (k text);
                     {setup}
                     CREATE ROLE {p}_early;
                     CREATE TABLE {p}_names (name text);
                     INSERT INTO {p}_names VALUES ('0');
                     DO $$
                     DECLARE r record;
                     BEGIN
                       BEGIN
                         {revoke}
                         FOR r IN SELECT name FROM {p}_names LOOP
                           EXECUTE format('SELECT 1/%s', r.name);
                         END LOOP;
                       EXCEPTION WHEN OTHERS THEN NULL;
                       END;
                     END $$;"
                ),
            ),
            ("0002.sql", &format!("CREATE ROLE {p}_late;")),
        ]);
        for role in ["early", "late"] {
            db.analyze_as(&format!("DELETE FROM {p}_t"), &format!("{p}_{role}"))
                .unwrap();
        }
    }
}

// ─── User code the analyzer doesn't run ─────────────────────────────────────

/// `{p}_grant(name)`: a PL/pgSQL function granting SELECT on `{p}_t` to the
/// role it is given, through `EXECUTE` (`options`: its own clauses, as
/// `SECURITY DEFINER`).
fn granting_function(p: &str, options: &str) -> String {
    format!(
        "CREATE FUNCTION {p}_grant(name text) RETURNS void LANGUAGE plpgsql {options} AS $$
         BEGIN
           EXECUTE format('GRANT SELECT ON {p}_t TO %I', name);
         END $$;"
    )
}

/// The tables and roles of the tests below: `{p}_t`, the table code may
/// grant on, `{p}_names`, naming `{p}_app`, and `{p}_app`.
fn granted_setup(p: &str) -> String {
    format!(
        "CREATE ROLE {p}_app;
         CREATE TABLE {p}_t (id int);
         CREATE TABLE {p}_names (name text);
         INSERT INTO {p}_names VALUES ('{p}_app');"
    )
}

#[test]
fn a_function_a_select_calls_per_row_may_grant() {
    // `SELECT f(x) FROM t` runs the function once per row: what it may do
    // is uncertain (PG grants, the table's one row naming the role). A
    // table created afterwards is out of its reach.
    let p = "uncsel";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}
             {}
             SELECT {p}_grant(name) FROM {p}_names;
             CREATE TABLE {p}_later (id int);",
            granted_setup(p),
            granting_function(p, "")
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
    assert_denied(
        &db,
        &format!("{p}_app"),
        &format!("SELECT id FROM {p}_later"),
        &format!("{p}_later"),
    );
}

#[test]
fn a_function_a_select_calls_in_its_where_clause_may_grant() {
    let p = "uncwhr";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}
             {}
             SELECT name FROM {p}_names WHERE {p}_grant(name) IS NULL;",
            granted_setup(p),
            granting_function(p, "")
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
}

#[test]
fn a_function_a_dml_statement_calls_may_grant() {
    let p = "uncdml";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}
             {}
             CREATE TABLE {p}_log (done text);
             INSERT INTO {p}_log SELECT {p}_grant(name)::text FROM {p}_names;",
            granted_setup(p),
            granting_function(p, "")
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
}

#[test]
fn a_function_performed_in_a_loop_over_rows_may_grant() {
    let p = "uncprf";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}
             {}
             {}",
            granted_setup(p),
            granting_function(p, ""),
            over_names(p, &format!("PERFORM {p}_grant(r.name);"))
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
}

#[test]
fn a_function_called_in_an_expression_may_grant() {
    // An assignment, a condition: PG runs the function; the analyzer only
    // computes its value (on a copy of the catalog).
    for (p, statement) in [
        ("uncasg", "v := uncasg_check(r.name);"),
        ("uncif", "IF uncif_check(r.name) THEN NULL; END IF;"),
        ("uncasc", "v := uncasc_check('uncasc_app');"),
    ] {
        let db = build_db(&[(
            "0001.sql",
            &format!(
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
            ),
        )]);
        db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
            .unwrap();
    }
}

#[test]
fn a_security_definer_or_set_routine_may_grant() {
    // Its body runs as its owner, or under its settings: the analyzer
    // doesn't run it, it records what it may do.
    let p = "uncsdf";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}
             {}
             SELECT {p}_grant('{p}_app');",
            granted_setup(p),
            granting_function(p, "SECURITY DEFINER")
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
    let p = "uncset";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}
             CREATE PROCEDURE {p}_grant() LANGUAGE plpgsql SET work_mem = '8MB' AS $$
             BEGIN
               GRANT SELECT ON {p}_t TO {p}_app;
             END $$;
             CALL {p}_grant();",
            granted_setup(p),
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
    // Called from a body the analyzer runs, too.
    let p = "uncsdc";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "{}
             CREATE PROCEDURE {p}_grant() LANGUAGE plpgsql SECURITY DEFINER AS $$
             BEGIN
               GRANT SELECT ON {p}_t TO {p}_app;
             END $$;
             DO $$ BEGIN CALL {p}_grant(); END $$;",
            granted_setup(p),
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
}

#[test]
fn a_trigger_a_write_fires_may_grant() {
    let p = "unctrg";
    let db = build_db(&[(
        "0001.sql",
        &format!(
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
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
}

#[test]
fn an_event_trigger_may_grant_on_every_table_created_while_it_exists() {
    // The event trigger grants on each table created: one created while it
    // exists may be readable; once it is dropped, a new table isn't.
    let p = "uncevt";
    let db = build_db(&[(
        "0001.sql",
        &format!(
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
             CREATE TABLE {p}_t (id int);
             DROP EVENT TRIGGER {p}_grant;
             CREATE TABLE {p}_after (id int);"
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
    assert_denied(
        &db,
        &format!("{p}_app"),
        &format!("SELECT id FROM {p}_after"),
        &format!("{p}_after"),
    );
}

#[test]
fn an_uncertain_owner_may_reset_the_sequences_a_truncate_restarts() {
    // `TRUNCATE … RESTART IDENTITY` needs the sequences' ownership, which
    // the loop may have given the role (with the table's).
    let p = "unctrn";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "CREATE ROLE {p}_app;
             CREATE TABLE {p}_t (id serial);
             CREATE TABLE {p}_names (name text);
             INSERT INTO {p}_names VALUES ('{p}_t');
             {}",
            over_names(
                p,
                &format!("EXECUTE format('ALTER TABLE %I OWNER TO {p}_app', r.name);")
            )
        ),
    )]);
    db.analyze_as(
        &format!("TRUNCATE {p}_t RESTART IDENTITY"),
        &format!("{p}_app"),
    )
    .unwrap();
}

#[test]
fn an_uncertain_owner_may_be_exempt_from_row_security() {
    // The table's owner isn't subject to its row-level security (but under
    // FORCE): with `row_security` off, a role that may own the table isn't
    // refused.
    let p = "uncrls";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "CREATE ROLE {p}_app;
             CREATE TABLE {p}_t (id int);
             ALTER TABLE {p}_t ENABLE ROW LEVEL SECURITY;
             CREATE TABLE {p}_names (name text);
             INSERT INTO {p}_names VALUES ('{p}_t');
             {}
             ALTER ROLE {p}_app SET row_security = off;",
            over_names(
                p,
                &format!("EXECUTE format('ALTER TABLE %I OWNER TO {p}_app', r.name);")
            )
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap();
}

#[test]
fn checks_made_as_an_uncertain_owner_pass_what_its_new_owner_may() {
    // A view's query is checked as its owner, a SECURITY DEFINER body runs
    // as its owner: the loop may have given both to `{p}_rich`, who can
    // read the table their recorded owner can't.
    let p = "uncown";
    let db = build_db(&[(
        "0001.sql",
        &format!(
            "CREATE ROLE {p}_app;
             CREATE ROLE {p}_poor;
             CREATE ROLE {p}_rich;
             CREATE TABLE {p}_t (id int);
             GRANT SELECT ON {p}_t TO {p}_rich;
             CREATE VIEW {p}_v AS SELECT id FROM {p}_t;
             ALTER VIEW {p}_v OWNER TO {p}_poor;
             GRANT SELECT ON {p}_v TO {p}_app;
             CREATE FUNCTION {p}_f() RETURNS bigint LANGUAGE sql SECURITY DEFINER
               AS $$ SELECT count(*) FROM public.{p}_t $$;
             ALTER FUNCTION {p}_f() OWNER TO {p}_poor;
             CREATE TABLE {p}_names (view text, function text);
             INSERT INTO {p}_names VALUES ('{p}_v', '{p}_f');
             DO $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT view, function FROM {p}_names LOOP
                 EXECUTE format('ALTER VIEW %I OWNER TO {p}_rich', r.view);
                 EXECUTE format('ALTER FUNCTION %I() OWNER TO {p}_rich', r.function);
               END LOOP;
             END $$;"
        ),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_v"), &format!("{p}_app"))
        .unwrap();
    db.analyze_as(&format!("SELECT {p}_f()"), &format!("{p}_app"))
        .unwrap();
}

#[test]
fn bundled_extensions_leave_the_catalog_certain() {
    // Their scripts call their own routines (some per row) and fire their
    // own triggers: none of that is code that may grant or alter roles.
    // (Off the oracle: the server under test lacks the third-party ones.)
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
            .unwrap();
        assert!(
            db.lint_uncertainty().is_empty(),
            "{name}: {:?}",
            db.lint_uncertainty()
        );
    }
}

// ─── What a statement reaches indirectly ───────────────────────────────────

/// `{p}_app`, `{p}_t` (what the code may grant it), `{p}_names` naming
/// `{p}_app`, and `{p}_fn(n text) RETURNS text`, granting SELECT on `{p}_t`
/// to `n` through `EXECUTE`.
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

/// Build [`indirect_setup`], `setup`, then `statement`: `{p}_app` may read
/// `{p}_t` (PG grants it).
#[track_caller]
fn reaches_the_grant(p: &str, setup: &str, statement: &str) {
    let db = build_db(&[(
        "0001.sql",
        &format!("{}\n{setup}\n{statement}", indirect_setup(p)),
    )]);
    db.analyze_as(&format!("SELECT id FROM {p}_t"), &format!("{p}_app"))
        .unwrap_or_else(|e| panic!("{statement}: {e}"));
    // Through what the function grants, not a catalog anything may have
    // changed in.
    assert_eq!(
        db.lint_uncertainty(),
        [typedpg_analyzer::LintUncertainty::GainedPrivileges(
            typedpg_analyzer::LintRoles::Every
        )],
        "{statement}"
    );
}

#[test]
fn an_aggregates_transition_function_may_grant() {
    let p = "uncagg";
    reaches_the_grant(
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
    reaches_the_grant(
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
fn a_column_default_may_grant() {
    let p = "uncdef";
    reaches_the_grant(
        p,
        &format!("CREATE TABLE {p}_log (n text, d text DEFAULT {p}_fn('{p}_app'));"),
        &format!("INSERT INTO {p}_log (n) SELECT name FROM {p}_names;"),
    );
}

#[test]
fn an_operators_function_may_grant() {
    let p = "uncopr";
    reaches_the_grant(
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
fn a_casts_function_may_grant() {
    let p = "unccst";
    reaches_the_grant(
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
fn a_views_function_may_grant() {
    let p = "uncvfn";
    reaches_the_grant(
        p,
        &format!("CREATE VIEW {p}_v AS SELECT {p}_fn(name) AS x FROM {p}_names;"),
        &format!("SELECT * FROM {p}_v;"),
    );
}

#[test]
fn a_rules_action_may_grant() {
    let p = "uncrul";
    reaches_the_grant(
        p,
        &format!(
            "CREATE TABLE {p}_log (n text);
             CREATE RULE {p}_rule AS ON INSERT TO {p}_log DO ALSO SELECT {p}_fn(NEW.n);"
        ),
        &format!("INSERT INTO {p}_log VALUES ('{p}_app');"),
    );
}

#[test]
fn a_foreign_key_cascade_fires_the_referencing_tables_triggers() {
    let p = "uncfkc";
    reaches_the_grant(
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

// ─── What doesn't widen the uncertainty ────────────────────────────────────

/// Build `sql`, then check `{p}_app` is still denied `{p}_secret`.
#[track_caller]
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

#[test]
fn a_trigger_fires_only_for_its_events() {
    // An AFTER DELETE trigger that grants: an INSERT doesn't fire it.
    let p = "uncevf";
    let db = stays_denied(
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
    assert!(
        db.lint_uncertainty().is_empty(),
        "{:?}",
        db.lint_uncertainty()
    );
}

#[test]
fn a_materialized_view_created_with_no_data_runs_nothing() {
    let p = "uncmnd";
    let db = stays_denied(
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
    assert!(
        db.lint_uncertainty().is_empty(),
        "{:?}",
        db.lint_uncertainty()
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
        let db = stays_denied(p, sql);
        assert!(
            db.lint_uncertainty().is_empty(),
            "{p}: {:?}",
            db.lint_uncertainty()
        );
    }
}

#[test]
fn an_event_trigger_enabling_row_security_leaves_only_it_uncertain() {
    // Common in Supabase projects: every new table gets row-level security.
    // Role checks stay certain but for it.
    let db = stays_denied(
        "uncb25",
        "CREATE FUNCTION uncb25_rls() RETURNS event_trigger LANGUAGE plpgsql AS $$
         DECLARE r record;
         BEGIN
           FOR r IN SELECT * FROM pg_event_trigger_ddl_commands()
                    WHERE command_tag = 'CREATE TABLE' LOOP
             EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', r.object_identity);
           END LOOP;
         END $$;
         CREATE EVENT TRIGGER uncb25_rls ON ddl_command_end EXECUTE FUNCTION uncb25_rls();
         CREATE TABLE uncb25_t (id int);
         DROP EVENT TRIGGER uncb25_rls;",
    );
    assert_eq!(
        db.lint_uncertainty(),
        [typedpg_analyzer::LintUncertainty::RowSecurity]
    );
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
fn an_update_of_a_column_only_the_code_names_may_fire_update_of_triggers() {
    let db = build_db(&[(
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
    )]);
    db.analyze_as("SELECT id FROM uncuof_secret", "uncuof_app")
        .unwrap();
}

#[test]
fn a_policys_function_may_grant() {
    // Row-level security applies to the writer: its policy's WITH CHECK
    // runs the function (which the superuser analysis walk bypasses).
    let db = build_db(&[(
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
         GRANT SELECT ON uncpol_names TO uncpol_writer;
         SET ROLE uncpol_writer;
         INSERT INTO uncpol_rt SELECT name FROM uncpol_names;
         RESET ROLE;",
    )]);
    db.analyze_as("SELECT id FROM uncpol_t", "uncpol_app")
        .unwrap();
}

#[test]
fn a_setting_set_per_row_leaves_only_the_settings_uncertain() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE uncstm_names (name text);
         INSERT INTO uncstm_names VALUES ('a');
         SELECT set_config('statement_timeout', (count(*) * 1000)::text, true)
           FROM uncstm_names;",
    )]);
    assert_eq!(
        db.lint_uncertainty(),
        [typedpg_analyzer::LintUncertainty::Settings]
    );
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
    assert!(
        db.lint_uncertainty().is_empty(),
        "{:?}",
        db.lint_uncertainty()
    );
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
fn a_role_quoted_around_an_unknown_part_may_be_any() {
    // `'GRANT … TO "' || r.name || '"'`: the grantee may be any role.
    let db = build_db(&[(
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
    )]);
    db.analyze_as("SELECT id FROM uncqtd_t", "uncqtd_app")
        .unwrap();
}

/// Apply `migrations` in order: one fails with the error of code that may
/// change the schema's structure out of the analyzer's sight — `code` (how
/// the error names it) may do `what` — whose advice names that migration.
/// The error, as `apply_migration` reports it.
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
fn what_code_out_of_sight_may_do_to_the_structure_fails_the_migration() {
    // Each statement runs once per row of a table: on objects only running
    // the code names. One that changes the schema's structure fails the DO
    // block; one that changes privileges, owners, trigger states, row-level
    // security or rows leaves the migration to go on, uncertain.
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
    for body in [
        "EXECUTE format('GRANT SELECT ON %I TO unckind_app', r.name);",
        "EXECUTE format('REVOKE SELECT ON %I FROM unckind_app', r.name);",
        "EXECUTE format('ALTER TABLE %I OWNER TO unckind_app', r.name);",
        "EXECUTE format('ALTER TABLE %I DISABLE TRIGGER USER', r.name);",
        "EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', r.name);",
        "EXECUTE format('TRUNCATE %I', r.name);",
        "EXECUTE format('INSERT INTO %I VALUES (1)', r.name);",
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
    assert!(
        db.lint_uncertainty().is_empty(),
        "{:?}",
        db.lint_uncertainty()
    );
}
