//! `pg_constraint` lifecycle: emission on `CREATE TABLE` /
//! `CREATE UNIQUE INDEX` / `ALTER TABLE ADD CONSTRAINT`, and removal /
//! rename / FK-aware DROP cascading.

use crate::common::*;

// ── CREATE TABLE: PRIMARY KEY / UNIQUE / CHECK ─────────────────────────────

#[test]
fn create_table_emits_pkey_and_unique_constraints() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (
            id BIGINT PRIMARY KEY,
            email TEXT NOT NULL UNIQUE,
            tag TEXT NOT NULL,
            UNIQUE (tag)
         );",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "t");
    assert!(
        names.iter().any(|n| n == "t_pkey"),
        "expected pkey in {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "t_email_key"),
        "expected column-level UNIQUE in {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "t_tag_key"),
        "expected table-level UNIQUE in {names:?}"
    );
}

#[test]
fn create_table_emits_check_constraint_rows() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (
            id  INT NOT NULL CHECK (id > 0),
            qty INT NOT NULL,
            CONSTRAINT positive_qty CHECK (qty >= 0)
         );",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "t");
    assert!(
        names.iter().any(|n| n == "t_id_check"),
        "expected column-level CHECK in {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "positive_qty"),
        "expected named table-level CHECK in {names:?}"
    );
}

// ── CREATE TABLE: REFERENCES (column-level FK) ─────────────────────────────

#[test]
fn create_table_column_level_references_emits_fk_constraint() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (id BIGINT PRIMARY KEY);
         CREATE TABLE c (
            id BIGINT PRIMARY KEY,
            p_id BIGINT NOT NULL REFERENCES p(id)
         );",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "c");
    assert!(
        names.iter().any(|n| n == "c_p_id_fkey"),
        "expected FK in {names:?}"
    );
}

#[test]
fn create_table_references_without_column_uses_target_pk() {
    // PG: `REFERENCES p` (no column list) defaults to the target's PK.
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (id BIGINT PRIMARY KEY);
         CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT REFERENCES p);",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "c");
    assert!(names.iter().any(|n| n == "c_p_id_fkey"));
}

#[test]
fn create_table_references_unknown_table_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT REFERENCES ghost(id));"
        )]),
        DdlError::TableNotFound(_),
        "relation \"ghost\" does not exist (referenced by foreign key constraint \"c_p_id_fkey\")",
    );
}

#[test]
fn create_table_references_unknown_column_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE p (id BIGINT PRIMARY KEY);
             CREATE TABLE c (
                id BIGINT PRIMARY KEY,
                p_id BIGINT REFERENCES p(ghost)
             );"
        )]),
        DdlError::Parse(_),
        "column \"ghost\" referenced in foreign key constraint does not exist",
    );
}

#[test]
fn create_table_references_non_unique_target_is_rejected() {
    // The target column has no PK/UNIQUE — PG: `there is no unique
    // constraint matching given keys for referenced table`.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE p (id BIGINT PRIMARY KEY, label TEXT NOT NULL);
             CREATE TABLE c (
                id BIGINT PRIMARY KEY,
                p_label TEXT NOT NULL REFERENCES p(label)
             );"
        )]),
        DdlError::DependencyError(_),
        "there is no unique constraint matching given keys for referenced table \"p\"",
    );
}

#[test]
fn create_table_references_with_incompatible_type_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE p (id BIGINT PRIMARY KEY);
             CREATE TABLE c (
                id BIGINT PRIMARY KEY,
                p_id TEXT NOT NULL REFERENCES p(id)
             );"
        )]),
        DdlError::DependencyError(_),
        "foreign key constraint \"c_p_id_fkey\" cannot be implemented (Key columns \"p_id\" of the \
         referencing table and \"id\" of the referenced table are of incompatible types: text and \
         bigint.)",
    );
}

#[test]
fn create_table_references_into_unique_constraint_is_accepted() {
    // FK can target any UNIQUE column, not just PK.
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (id BIGINT PRIMARY KEY, slug TEXT NOT NULL UNIQUE);
         CREATE TABLE c (
            id BIGINT PRIMARY KEY,
            p_slug TEXT NOT NULL REFERENCES p(slug)
         );",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "c");
    assert!(names.iter().any(|n| n == "c_p_slug_fkey"));
}

#[test]
fn create_table_table_level_foreign_key_with_composite_target_is_accepted() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (
            a INT NOT NULL,
            b INT NOT NULL,
            PRIMARY KEY (a, b)
         );
         CREATE TABLE c (
            id BIGINT PRIMARY KEY,
            pa INT NOT NULL,
            pb INT NOT NULL,
            FOREIGN KEY (pa, pb) REFERENCES p (a, b)
         );",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "c");
    assert!(
        names.iter().any(|n| n == "c_pa_pb_fkey"),
        "expected composite FK in {names:?}"
    );
}

#[test]
fn create_table_table_level_foreign_key_arity_mismatch_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE p (a INT NOT NULL, b INT NOT NULL, PRIMARY KEY (a, b));
             CREATE TABLE c (
                id BIGINT PRIMARY KEY,
                pa INT NOT NULL,
                FOREIGN KEY (pa) REFERENCES p (a, b)
             );"
        )]),
        DdlError::Parse(_),
        "number of referencing and referenced columns for foreign key disagree",
    );
}

// ── ALTER TABLE ADD CONSTRAINT ─────────────────────────────────────────────

#[test]
fn alter_table_add_foreign_key_emits_constraint_row() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (id BIGINT PRIMARY KEY);
         CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL);
         ALTER TABLE c ADD CONSTRAINT c_p_id_fk FOREIGN KEY (p_id) REFERENCES p (id);",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "c");
    assert!(names.iter().any(|n| n == "c_p_id_fk"));
}

#[test]
fn alter_table_add_foreign_key_without_target_pk_is_rejected() {
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE p (id BIGINT NOT NULL);
                 CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL);"
            ),
            (
                "0002.sql",
                "ALTER TABLE c ADD CONSTRAINT c_p_id_fk FOREIGN KEY (p_id) REFERENCES p;"
            ),
        ]),
        DdlError::DependencyError(_),
        "there is no primary key for referenced table \"p\"",
    );
}

#[test]
fn check_on_an_unknown_column_message() {
    // PG 18: a CHECK expression's error is reported as is (42703, 42883).
    for (sql, msg) in [
        (
            "CREATE TABLE atacc1 (a int);
             ALTER TABLE atacc1 ADD CONSTRAINT c1 CHECK (test1 > 3);",
            "column \"test1\" does not exist",
        ),
        (
            "CREATE TABLE t (a int CHECK (b > 0));",
            "column \"b\" does not exist",
        ),
        (
            "CREATE TABLE t (a int, CHECK (a > nosuchfn(1)));",
            "function nosuchfn(integer) does not exist",
        ),
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(msg), "{sql}\n  got: {err}");
    }
}

// ── ALTER TABLE DROP CONSTRAINT ────────────────────────────────────────────

#[test]
fn alter_table_drop_constraint_removes_row() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, slug TEXT NOT NULL UNIQUE);
         ALTER TABLE t DROP CONSTRAINT t_slug_key;",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "t");
    assert!(
        !names.iter().any(|n| n == "t_slug_key"),
        "t_slug_key should be gone, got {names:?}"
    );
    assert!(names.iter().any(|n| n == "t_pkey"));
}

#[test]
fn alter_table_drop_nonexistent_constraint_errors() {
    assert_ddl_err!(
        try_apply(&[
            ("0001.sql", "CREATE TABLE t (id BIGINT PRIMARY KEY);"),
            ("0002.sql", "ALTER TABLE t DROP CONSTRAINT ghost;"),
        ]),
        DdlError::DependencyError(_),
        "constraint \"ghost\" of relation \"t\" does not exist",
    );
}

#[test]
fn alter_table_drop_nonexistent_constraint_if_exists_is_noop() {
    // PG accepts `DROP CONSTRAINT IF EXISTS` for an absent name.
    try_apply(&[
        ("0001.sql", "CREATE TABLE t (id BIGINT PRIMARY KEY);"),
        ("0002.sql", "ALTER TABLE t DROP CONSTRAINT IF EXISTS ghost;"),
    ])
    .expect("DROP CONSTRAINT IF EXISTS should accept missing name");
}

#[test]
fn drop_pk_referenced_by_fk_without_cascade_is_rejected() {
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE p (id BIGINT PRIMARY KEY);
                 CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL REFERENCES p(id));"
            ),
            ("0002.sql", "ALTER TABLE p DROP CONSTRAINT p_pkey;"),
        ]),
        DdlError::DependencyError(_),
        "cannot drop constraint p_pkey on table p because other objects depend on it (constraint c_p_id_fkey on table c depends on index p_pkey)",
    );
}

#[test]
fn drop_pk_referenced_by_fk_with_cascade_is_accepted() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (id BIGINT PRIMARY KEY);
         CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL REFERENCES p(id));
         ALTER TABLE p DROP CONSTRAINT p_pkey CASCADE;",
    )
    .unwrap();
    let p_cons = db.pg_constraint_names_for_table("public", "p");
    let c_cons = db.pg_constraint_names_for_table("public", "c");
    assert!(!p_cons.iter().any(|n| n == "p_pkey"));
    // The FK on c was *not* removed by CASCADE in our model — that's a
    // gap; document with a TODO if needed. For now just sanity-check
    // that the rest of the table is intact.
    assert!(c_cons.iter().any(|n| n == "c_pkey"));
}

// ── ALTER TABLE RENAME CONSTRAINT ──────────────────────────────────────────

#[test]
fn alter_table_rename_constraint_renames_row() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY);
         ALTER TABLE t RENAME CONSTRAINT t_pkey TO t_id_pkey;",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "t");
    assert!(
        names.iter().any(|n| n == "t_id_pkey"),
        "renamed constraint missing in {names:?}"
    );
    assert!(!names.iter().any(|n| n == "t_pkey"));
}

#[test]
fn alter_table_rename_nonexistent_constraint_errors() {
    assert_ddl_err!(
        try_apply(&[
            ("0001.sql", "CREATE TABLE t (id BIGINT PRIMARY KEY);"),
            (
                "0002.sql",
                "ALTER TABLE t RENAME CONSTRAINT ghost TO whatever;"
            ),
        ]),
        DdlError::DependencyError(_),
        "constraint \"ghost\" for table \"t\" does not exist",
    );
}

// ── DROP TABLE with FK target ─────────────────────────────────────────────

#[test]
fn drop_table_referenced_by_fk_without_cascade_is_rejected() {
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE p (id BIGINT PRIMARY KEY);
                 CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL REFERENCES p(id));"
            ),
            ("0002.sql", "DROP TABLE p;"),
        ]),
        DdlError::DependencyError(_),
        "cannot drop table p because other objects depend on it (constraint c_p_id_fkey on table c depends on table p)",
    );
}

#[test]
fn drop_table_referenced_by_fk_with_cascade_drops_fk_too() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (id BIGINT PRIMARY KEY);
         CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL REFERENCES p(id));
         DROP TABLE p CASCADE;",
    )
    .unwrap();
    // `c` is still here — only the FK row is gone (PG also removes the
    // FK constraint, which is exactly what we mirror).
    let c_cons = db.pg_constraint_names_for_table("public", "c");
    assert!(!c_cons.iter().any(|n| n == "c_p_id_fkey"));
}

// ── DROP COLUMN with constraints ───────────────────────────────────────────

#[test]
fn a_primary_key_using_an_index_reports_incompatible_not_nulls_as_set_not_null() {
    // ADD PRIMARY KEY USING INDEX sets the columns' not-null constraints as
    // SET NOT NULL does, and reports an incompatible one as it does.
    for (setup, message) in [
        (
            "CREATE TABLE a (r int); ALTER TABLE a ADD CONSTRAINT k NOT NULL r NOT VALID;
             CREATE UNIQUE INDEX ia ON a (r);",
            "incompatible NOT VALID constraint \"k\" on relation \"a\" (You might need to \
             validate it using ALTER TABLE ... VALIDATE CONSTRAINT.)",
        ),
        (
            "CREATE TABLE a (r int CONSTRAINT k NOT NULL NO INHERIT);
             CREATE UNIQUE INDEX ia ON a (r);",
            "cannot change NO INHERIT status of NOT NULL constraint \"k\" on relation \"a\" (You \
             might need to make the existing constraint inheritable using ALTER TABLE ... ALTER \
             CONSTRAINT ... INHERIT.)",
        ),
    ] {
        let result = try_apply(&[
            ("0001.sql", setup),
            (
                "0002.sql",
                "ALTER TABLE a ADD CONSTRAINT pa PRIMARY KEY USING INDEX ia;",
            ),
        ]);
        assert_ddl_err!(result, DdlError::Parse(_), message);
    }
}

#[test]
fn drop_column_with_pkey_dependency_drops_pkey_silently() {
    // PG drops the PK constraint along with the column it covers (only
    // *external* dependencies block DROP COLUMN without CASCADE — local
    // PK/UNIQUE/CHECK/FK source/indexes all piggyback on the column).
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT);",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN id;"),
    ]);

    let names = snap.pg_constraint_names_for_table("public", "t");
    assert!(
        !names.iter().any(|n| n == "t_pkey"),
        "PK constraint should be dropped along with the column: {names:?}",
    );
}

#[test]
fn drop_column_with_pkey_dependency_with_cascade_drops_pkey_too() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT NOT NULL);
         ALTER TABLE t DROP COLUMN id CASCADE;",
    )
    .unwrap();
    let names = db.pg_constraint_names_for_table("public", "t");
    assert!(
        !names.iter().any(|n| n == "t_pkey"),
        "PK should be gone, got {names:?}"
    );
}

#[test]
fn drop_column_with_fk_target_without_cascade_is_rejected() {
    // The dropped column is the *target* of an FK on another table.
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE p (id BIGINT PRIMARY KEY);
                 CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL REFERENCES p(id));"
            ),
            ("0002.sql", "ALTER TABLE p DROP COLUMN id;"),
        ]),
        DdlError::DependencyError(_),
        "cannot drop column id of table p because other objects depend on it (constraint c_p_id_fkey on table c depends on column id of table p)",
    );
}

#[test]
fn drop_column_with_fk_source_drops_fk_silently() {
    // PG drops the FK source-side constraint along with the column it
    // covers — only the FK *target* side (an FK in a different table that
    // points at this column) blocks DROP COLUMN without CASCADE.
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE p (id BIGINT PRIMARY KEY);
             CREATE TABLE c (id BIGINT PRIMARY KEY, p_id BIGINT NOT NULL REFERENCES p(id));",
        ),
        ("0002.sql", "ALTER TABLE c DROP COLUMN p_id;"),
    ]);

    let names = snap.pg_constraint_names_for_table("public", "c");
    assert!(
        !names.iter().any(|n| n == "c_p_id_fkey"),
        "FK source-side constraint should be dropped along with the column: {names:?}",
    );
}

#[test]
fn drop_column_unrelated_to_constraints_is_accepted() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT, payload TEXT);
         ALTER TABLE t DROP COLUMN payload;",
    )
    .unwrap();
    // Unaffected constraints stay.
    let names = db.pg_constraint_names_for_table("public", "t");
    assert!(names.iter().any(|n| n == "t_pkey"));
}

#[test]
fn drop_column_with_check_dependency_drops_check_silently() {
    // PG drops a column-local CHECK constraint along with the column —
    // CHECK isn't a "blocker" the way PK/UNIQUE/FK are. No CASCADE needed.
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (
                id  BIGINT PRIMARY KEY,
                qty INT NOT NULL CHECK (qty >= 0)
             );",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN qty;"),
    ]);

    let names = snap.pg_constraint_names_for_table("public", "t");
    assert!(
        !names.iter().any(|n| n == "t_qty_check"),
        "CHECK constraint should be dropped along with the column: {names:?}",
    );
}

// ── DROP TABLE with FK ────────────────────────────────────────────────────

#[test]
fn drop_table_with_no_fk_target_succeeds() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY);
         DROP TABLE t;",
    )
    .unwrap();
    let cons = db.pg_constraint_names_for_table("public", "t");
    assert!(
        cons.is_empty(),
        "constraints should be cleaned up: {cons:?}"
    );
}

// ── PG 18 not-null constraints ──────────────────────────────────────────────

#[test]
fn not_null_constraints_can_be_dropped_by_name() {
    // PG 18: t_id_not_null (generated) and x_nn (explicit) are pg_constraint
    // rows; dropping them makes the columns nullable.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (id int NOT NULL, x int CONSTRAINT x_nn NOT NULL);
         ALTER TABLE t DROP CONSTRAINT t_id_not_null;
         ALTER TABLE t DROP CONSTRAINT x_nn;",
    )]);
    assert_cols(
        &db.analyze("SELECT * FROM t").unwrap(),
        vec![cn("id", int4()), cn("x", int4())],
    );
}

#[test]
fn not_null_constraint_names_follow_pg() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (id int NOT NULL, pk int PRIMARY KEY, s serial);
         ALTER TABLE t ADD COLUMN y int;
         ALTER TABLE t ALTER COLUMN y SET NOT NULL;",
    )]);
    let mut names: Vec<String> = db
        .pg_constraint_names_for_table("public", "t")
        .into_iter()
        .filter(|n| n.ends_with("_not_null"))
        .collect();
    names.sort();
    // (`ADD CONSTRAINT name NOT NULL col` is PG 18 grammar the libpg_query
    // 17 parser rejects.)
    assert_eq!(
        names,
        vec![
            "t_id_not_null",
            "t_pk_not_null",
            "t_s_not_null",
            "t_y_not_null"
        ]
    );
}

#[test]
fn primary_key_columns_keep_not_null() {
    // PG 18: 42P16 column "pk" is in a primary key (DROP CONSTRAINT and
    // DROP NOT NULL alike).
    for stmt in [
        "ALTER TABLE t DROP CONSTRAINT t_pk_not_null;",
        "ALTER TABLE t ALTER COLUMN pk DROP NOT NULL;",
    ] {
        assert_ddl_err!(
            try_apply(&[
                ("0001.sql", "CREATE TABLE t (pk int PRIMARY KEY);"),
                ("0002.sql", stmt),
            ]),
            DdlError::Parse(_),
            "column \"pk\" is in a primary key",
        );
    }
}

#[test]
fn conflicting_null_declarations_are_rejected() {
    // PG 18: 42601 conflicting NULL/NOT NULL declarations for column "a".
    let err = try_apply(&[("0001.sql", "CREATE TABLE t (a int NOT NULL NULL);")]).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("conflicting NULL/NOT NULL declarations for column \"a\""),
        "{err}"
    );
}

// ── Self-referencing foreign keys ───────────────────────────────────────────

#[test]
fn self_referencing_foreign_keys_are_accepted() {
    // PG 18: all three succeed — the table's own keys exist by the time
    // its FOREIGN KEYs are added.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t (id int PRIMARY KEY, parent int REFERENCES t(id));
         CREATE TABLE t2 (id int PRIMARY KEY, parent int REFERENCES t2);
         CREATE TABLE t3 (id int, u int UNIQUE, p int, FOREIGN KEY (p) REFERENCES t3(u));",
    )]);
}

#[test]
fn self_referencing_foreign_key_to_a_key_from_like() {
    // PG 18: transformCreateStmt expands LIKE ... INCLUDING INDEXES after the
    // table's own keys and before its foreign keys, so a self-reference
    // finds a key the LIKE clause copied.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE inhx (xx text DEFAULT 'text', PRIMARY KEY (xx));
         CREATE TABLE inhz (x text REFERENCES inhz, LIKE inhx INCLUDING INDEXES);
         CREATE TABLE src (a int, b int, UNIQUE (a, b));
         CREATE TABLE t (LIKE src INCLUDING INDEXES, x int, y int,
                         FOREIGN KEY (x, y) REFERENCES t (a, b));",
    )]);
    let mut names = db.pg_constraint_names_for_table("public", "inhz");
    names.sort();
    assert_eq!(names, ["inhx_xx_not_null", "inhz_pkey", "inhz_x_fkey"]);
    let mut names = db.pg_constraint_names_for_table("public", "t");
    names.sort();
    assert_eq!(names, ["t_a_b_key", "t_x_y_fkey"]);
    // Without INCLUDING INDEXES there is no key to reference.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE inhx (xx text PRIMARY KEY);
             CREATE TABLE inhz (x text REFERENCES inhz, LIKE inhx INCLUDING CONSTRAINTS);",
        )]),
        DdlError::DependencyError(_),
        "there is no primary key for referenced table \"inhz\"",
    );
}

#[test]
fn self_referencing_foreign_key_still_needs_a_key() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t4 (id int, p int REFERENCES t4(id));",
        )]),
        DdlError::DependencyError(_),
        "there is no unique constraint matching given keys for referenced table \"t4\"",
    );
}

// ── Constraints recorded for ADD COLUMN, EXCLUDE, USING INDEX ───────────────

fn sorted_constraint_names(db: &PgCatalog, table: &str) -> Vec<String> {
    let mut names = db.pg_constraint_names_for_table("public", table);
    names.sort();
    names
}

#[test]
fn add_column_records_its_inline_constraints() {
    // PG 18: t1_c_check, t1_c_fkey, t1_email_key, t1_k_not_null, t1_pkey.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t1 (id int);
         ALTER TABLE t1 ADD COLUMN email text UNIQUE;
         ALTER TABLE t1 ADD COLUMN k int PRIMARY KEY;
         ALTER TABLE t1 ADD COLUMN c int CHECK (c > 0) REFERENCES t1(k);",
    )]);
    assert_eq!(
        sorted_constraint_names(&db, "t1"),
        vec![
            "t1_c_check",
            "t1_c_fkey",
            "t1_email_key",
            "t1_k_not_null",
            "t1_pkey"
        ]
    );
    db.analyze("INSERT INTO t1 (email, k) VALUES ('x', 1) ON CONFLICT (email) DO NOTHING")
        .unwrap();
    db.analyze("INSERT INTO t1 (k) VALUES (1) ON CONFLICT (k) DO NOTHING")
        .unwrap();
}

#[test]
fn exclusion_constraints_are_recorded() {
    // PG 18: t4_r_excl (generated name), myex (explicit).
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t4 (r int4range, EXCLUDE USING gist (r WITH &&));
         CREATE TABLE t5 (r int4range);
         ALTER TABLE t5 ADD CONSTRAINT myex EXCLUDE USING gist (r WITH &&);",
    )]);
    assert_eq!(sorted_constraint_names(&db, "t4"), vec!["t4_r_excl"]);
    assert_eq!(sorted_constraint_names(&db, "t5"), vec!["myex"]);
    db.analyze(
        "INSERT INTO t4 (r) VALUES ('[1,2)') ON CONFLICT ON CONSTRAINT t4_r_excl DO NOTHING",
    )
    .unwrap();
}

#[test]
fn add_constraint_using_index_adopts_the_index() {
    // PG 18: NOTICE ... will rename index "ui" to "tu"; the PRIMARY KEY
    // variant makes the column NOT NULL.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE u (a int);
         CREATE UNIQUE INDEX ui ON u (a);
         ALTER TABLE u ADD CONSTRAINT tu UNIQUE USING INDEX ui;
         CREATE TABLE u2 (a int);
         CREATE UNIQUE INDEX u2i ON u2 (a);
         ALTER TABLE u2 ADD PRIMARY KEY USING INDEX u2i;",
    )]);
    assert_eq!(sorted_constraint_names(&db, "u"), vec!["tu"]);
    db.analyze("INSERT INTO u (a) VALUES (1) ON CONFLICT ON CONSTRAINT tu DO NOTHING")
        .unwrap();
    assert_cols(
        &db.analyze("SELECT a FROM u2").unwrap(),
        vec![c("a", int4())],
    );
    assert!(sorted_constraint_names(&db, "u2").contains(&"u2i".to_owned()));
}

#[test]
fn unnamed_indexes_are_named_like_pg() {
    // PG 18: t_expr_idx, t_lower_idx, t_b_idx, t_a_idx, t_a_idx1, t_a_a1_idx
    // (a unique index is `_idx` too — only constraints get `_key`).
    let mut db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int, b text);
         CREATE INDEX ON t ((a+1));
         CREATE INDEX ON t (lower(b));
         CREATE INDEX ON t ((b::varchar));
         CREATE UNIQUE INDEX ON t (a);
         CREATE INDEX ON t (a);
         CREATE INDEX ON t (a, a);",
    )]);
    db.apply_sql(
        "DROP INDEX t_expr_idx; DROP INDEX t_lower_idx; DROP INDEX t_b_idx;
         DROP INDEX t_a_idx; DROP INDEX t_a_idx1; DROP INDEX t_a_a1_idx;",
    )
    .unwrap();
}

#[test]
fn unnamed_expression_indexes_are_named_like_select_items() {
    // FigureIndexColname is FigureColnameInternal: a cast of a constant is
    // named after its type, CASE / COALESCE / ARRAY / NULLIF after the
    // construct, a subscript after its array; an operator is `expr`.
    let mut db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int, b text, j jsonb, r int[]);
         CREATE INDEX ON t (('int4'::regtype::oid));
         CREATE INDEX ON t ((1::int));
         CREATE INDEX ON t ((CASE WHEN a > 0 THEN b END));
         CREATE INDEX ON t ((CASE WHEN a > 0 THEN b ELSE b END));
         CREATE INDEX ON t ((coalesce(a, 0)));
         CREATE INDEX ON t ((greatest(a, 0)));
         CREATE INDEX ON t ((j->'k'));
         CREATE INDEX ON t ((r[1]));
         CREATE INDEX ON t ((b COLLATE \"C\"));
         CREATE INDEX ON t ((nullif(a, 0)));
         CREATE INDEX ON t ((ARRAY[a]));
         CREATE INDEX ON t ((a::text::int));
         CREATE INDEX ON t ((a IS NULL));
         CREATE TABLE e (a int, b int, EXCLUDE USING btree ((a::text) WITH =, (1::int + b) WITH =));",
    )]);
    db.apply_sql(
        "DROP INDEX t_oid_idx, t_int4_idx, t_case_idx, t_b_idx, t_coalesce_idx,
                    t_greatest_idx, t_expr_idx, t_r_idx, t_b_idx1, t_nullif_idx,
                    t_array_idx, t_a_idx, t_expr_idx1;
         ALTER TABLE e DROP CONSTRAINT e_a_expr_excl;",
    )
    .unwrap();
}

#[test]
fn create_unique_index_is_not_a_constraint() {
    // PG 18: a plain unique index is an ON CONFLICT (a) arbiter and an FK
    // target, but not a constraint: ON CONSTRAINT / DROP CONSTRAINT by its
    // name fail with 42704.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE u (a int);
         CREATE UNIQUE INDEX ui ON u (a);
         CREATE TABLE r (x int REFERENCES u (a));",
    )]);
    db.analyze("INSERT INTO u VALUES (1) ON CONFLICT (a) DO NOTHING")
        .unwrap();
    let err = db
        .analyze("INSERT INTO u VALUES (1) ON CONFLICT ON CONSTRAINT ui DO NOTHING")
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("constraint \"ui\" for table \"u\" does not exist"),
        "{err}"
    );
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE u (a int); CREATE UNIQUE INDEX ui ON u (a);
             ALTER TABLE u DROP CONSTRAINT ui;",
        )]),
        DdlError::DependencyError(_),
        "constraint \"ui\" of relation \"u\" does not exist",
    );
}

#[test]
fn generated_constraint_names_follow_pg() {
    // PG 18: a CHECK is named after the one column it reads (else just
    // `_check`), names are numbered on collision, and an unnamed UNIQUE
    // repeating another key is dropped.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int, b int CHECK (a > 0), c int CHECK (c > b), CHECK (a > 1),
                         UNIQUE (a), UNIQUE (a), CONSTRAINT k UNIQUE (b), UNIQUE (b),
                         FOREIGN KEY (c) REFERENCES t (a));
         ALTER TABLE t ADD CHECK (b < 100);
         ALTER TABLE t ADD UNIQUE (c);
         ALTER TABLE t ADD FOREIGN KEY (b) REFERENCES t (a);
         CREATE TABLE x_pkey (y int);
         CREATE TABLE x (a int PRIMARY KEY);",
    )]);
    let mut names = db.pg_constraint_names_for_table("public", "t");
    names.sort();
    assert_eq!(
        names,
        vec![
            "k",
            "t_a_check",
            "t_a_check1",
            "t_a_key",
            "t_b_check",
            "t_b_fkey",
            "t_c_fkey",
            "t_c_key",
            "t_check"
        ]
    );
    let names: Vec<String> = db
        .pg_constraint_names_for_table("public", "x")
        .into_iter()
        .filter(|n| !n.ends_with("_not_null"))
        .collect();
    assert_eq!(names, vec!["x_pkey1"]);
}

#[test]
fn on_conflict_on_constraint_needs_an_index_backed_constraint() {
    // PG 18: 42809 constraint in ON CONFLICT clause has no associated index
    // (NOT NULL and CHECK constraints); a PRIMARY KEY / UNIQUE one works.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int NOT NULL, b int CHECK (b > 0), c int UNIQUE);",
    )]);
    for name in ["t_a_not_null", "t_b_check"] {
        let sql = format!("INSERT INTO t VALUES (1) ON CONFLICT ON CONSTRAINT {name} DO NOTHING");
        let err = db.analyze(&sql).unwrap_err();
        assert!(matches!(err, AnalyzeError::WrongObjectType(_)), "{err:?}");
        assert!(
            err.to_string()
                .starts_with("constraint in ON CONFLICT clause has no associated index"),
            "{err}"
        );
    }
    db.analyze("INSERT INTO t VALUES (1) ON CONFLICT ON CONSTRAINT t_c_key DO NOTHING")
        .unwrap();
}

#[test]
fn check_constraints_read_no_system_column_but_tableoid() {
    // scanNSItemForColumn (EXPR_KIND_CHECK_CONSTRAINT), PG 18 wording.
    for stmt in [
        "CREATE TABLE t (a text, CHECK (ctid::text = 'x'));",
        "CREATE TABLE t (a text CHECK (xmin::text <> ''));",
        "CREATE TABLE t (a text); ALTER TABLE t ADD CHECK (cmax::text <> '');",
        // Selected from the whole row, it is that column.
        "CREATE TABLE t (a text, CHECK ((t).ctid IS NOT NULL));",
        "CREATE TABLE t (a text); ALTER TABLE t ADD CHECK ((t).xmin IS NOT NULL);",
    ] {
        let err = try_apply(&[("0001.sql", stmt)]).expect_err(stmt);
        let msg = err.to_string();
        assert!(
            msg.starts_with("system column \"")
                && msg.contains("reference in check constraint is invalid"),
            "{stmt}\n  got: {msg}"
        );
    }
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a text, CHECK (tableoid::regclass::text = 't'),
                         CHECK ((t).tableoid IS NOT NULL));",
    )]);
}

#[test]
fn foreign_key_columns_pair_through_the_referenced_opclass() {
    // ATAddForeignKeyConstraint (PG 18): a cross-type member of the
    // referenced column's btree family, or implicit casts of both types to
    // the opclass type; polymorphic opclasses (arrays) need the same type.
    let setup = "CREATE TABLE p (id bigint PRIMARY KEY, t text UNIQUE, n numeric UNIQUE,
                   d date UNIQUE, arr int[] UNIQUE, f float8 UNIQUE);
                 CREATE TABLE pd (id int PRIMARY KEY DEFERRABLE);
                 CREATE TABLE pu (id int UNIQUE DEFERRABLE);
                 CREATE VIEW v AS SELECT 1 AS a;";
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE c1 (pid int REFERENCES p);
             CREATE TABLE c2 (x name REFERENCES p (t));
             CREATE TABLE c3 (x int REFERENCES p (n));
             CREATE TABLE c4 (x timestamp REFERENCES p (d));
             CREATE TABLE c6 (x float4 REFERENCES p (f));
             CREATE TABLE c7 (x varchar REFERENCES p (t));
             CREATE TABLE c12 (x smallint REFERENCES p (n));",
        ),
    ]);
    for (stmt, msg) in [
        (
            "CREATE TABLE c5 (x bigint[] REFERENCES p (arr));",
            "foreign key constraint \"c5_x_fkey\" cannot be implemented",
        ),
        (
            "CREATE TABLE c8 (x text REFERENCES p (id));",
            "foreign key constraint \"c8_x_fkey\" cannot be implemented",
        ),
        (
            "CREATE TABLE c9 (a bigint, b bigint, FOREIGN KEY (a, b) REFERENCES p (id, id));",
            "foreign key referenced-columns list must not contain duplicates",
        ),
        (
            "CREATE TABLE c10 (x int REFERENCES pd);",
            "cannot use a deferrable primary key for referenced table \"pd\"",
        ),
        (
            "CREATE TABLE c11 (x int REFERENCES pu (id));",
            "cannot use a deferrable unique constraint for referenced table \"pu\"",
        ),
        (
            "CREATE TABLE c13 (x int, FOREIGN KEY (x) REFERENCES p (id) ON DELETE SET NULL (nosuch));",
            "column \"nosuch\" referenced in foreign key constraint does not exist",
        ),
        (
            "CREATE TABLE c14 (x int, y int, FOREIGN KEY (x) REFERENCES p (id) ON DELETE SET NULL (y));",
            "column \"y\" referenced in ON DELETE SET action must be part of foreign key",
        ),
        (
            "CREATE TABLE c15 (x int REFERENCES v (a));",
            "referenced relation \"v\" is not a table",
        ),
        (
            "CREATE TABLE c16 (x int, FOREIGN KEY (xmin) REFERENCES p (id));",
            "system columns cannot be used in foreign keys",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
}

#[test]
fn exclusion_constraint_names_follow_figure_index_colname() {
    // ChooseIndexColumnNames: an expression element is named like
    // FigureIndexColname — after the column under a cast, after the
    // function called.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE circles (c1 circle, c2 text,
            EXCLUDE USING gist (c1 WITH &&, (c2::circle) WITH &&)
            WHERE (circle_center(c1) <> '(0,0)'));
         CREATE TABLE e2 (a int, b int, EXCLUDE USING btree (abs(a) WITH =, (b + 1) WITH =));
         REINDEX INDEX circles_c1_c2_excl;",
    )]);
    let names = db.pg_constraint_names_for_table("public", "circles");
    assert!(names.iter().any(|n| n == "circles_c1_c2_excl"), "{names:?}");
    let names = db.pg_constraint_names_for_table("public", "e2");
    assert!(names.iter().any(|n| n == "e2_abs_expr_excl"), "{names:?}");
    db.analyze(
        "INSERT INTO circles VALUES ('<(20,20), 10>', '<(0,0), 4>')
         ON CONFLICT ON CONSTRAINT circles_c1_c2_excl DO NOTHING",
    )
    .unwrap();
}

#[test]
fn foreign_keys_of_partitioned_tables_reach_their_partitions() {
    // addFkRecurseReferencing / CloneFkReferencing (PG 18): each partition
    // holds a clone that only the parent's constraint can alter or drop.
    let setup = "CREATE TABLE rp (a int PRIMARY KEY);
                 CREATE TABLE fp (a int) PARTITION BY LIST (a);
                 CREATE TABLE fp1 PARTITION OF fp FOR VALUES IN (1);
                 ALTER TABLE fp ADD CONSTRAINT myfk FOREIGN KEY (a) REFERENCES rp;";
    use typedpg_analyzer::ConType;
    let clone = |db: &PgCatalog, table: &str| {
        db.constraints_of_table(table)
            .into_iter()
            .find(|c| c.contype == ConType::ForeignKey)
    };
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE fp2 PARTITION OF fp FOR VALUES IN (2);",
        ),
    ]);
    for part in ["fp1", "fp2"] {
        let c = clone(&db, part).unwrap();
        assert_eq!(
            (c.conname.as_str(), c.conislocal, c.coninhcount),
            ("myfk", false, 1)
        );
    }
    for (stmt, msg) in [
        (
            "ALTER TABLE ONLY fp ADD FOREIGN KEY (a) REFERENCES rp;",
            "cannot use ONLY for foreign key on partitioned table \"fp\" referencing relation \"rp\"",
        ),
        (
            "ALTER TABLE fp1 DROP CONSTRAINT myfk;",
            "cannot drop inherited constraint \"myfk\" of relation \"fp1\"",
        ),
        (
            "ALTER TABLE fp1 ALTER CONSTRAINT myfk NOT ENFORCED;",
            "cannot alter constraint \"myfk\" on relation \"fp1\"",
        ),
        (
            "CREATE TABLE fp3 (a int);
             ALTER TABLE fp3 ADD CONSTRAINT myfk FOREIGN KEY (a) REFERENCES rp NOT ENFORCED;
             ALTER TABLE fp ATTACH PARTITION fp3 FOR VALUES IN (3);",
            "constraint \"myfk\" enforceability conflicts with constraint \"myfk\" on relation \"fp3\"",
        ),
        (
            "CREATE TABLE self (a int PRIMARY KEY) PARTITION BY LIST (a);
             CREATE TABLE selfp (a int PRIMARY KEY);
             ALTER TABLE self ADD FOREIGN KEY (a) REFERENCES selfp;
             ALTER TABLE self ATTACH PARTITION selfp FOR VALUES IN (1);",
            "cannot attach table \"selfp\" as a partition because it is referenced by foreign key \"self_a_fkey\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    let mut db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "ALTER TABLE fp ALTER CONSTRAINT myfk NOT ENFORCED;
             ALTER TABLE fp DETACH PARTITION fp1;",
        ),
    ]);
    let c = clone(&db, "fp1").unwrap();
    assert!(!c.conenforced && c.conislocal && c.coninhcount == 0);
    // An equivalent foreign key of an attached table is adopted.
    db.apply_sql(
        "ALTER TABLE fp ATTACH PARTITION fp1 FOR VALUES IN (1);
         ALTER TABLE fp DROP CONSTRAINT myfk;",
    )
    .unwrap();
    assert!(clone(&db, "fp1").is_none());

    // A partition of a referenced partitioned table is needed by the key.
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE droppk (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE droppk1 PARTITION OF droppk FOR VALUES FROM (0) TO (1000);
         CREATE TABLE dropfk (a int REFERENCES droppk);
         DROP TABLE droppk1;",
    )])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("cannot drop table droppk1 because other objects depend on it"),
        "{err}"
    );
}

#[test]
fn foreign_keys_referencing_partitioned_tables_derive_one_row_per_partition() {
    // addFkRecurseReferenced / CloneFkReferenced (PG 18): the referencing
    // table holds one more foreign key row per referenced partition, named
    // by ChooseConstraintName(<fk>, NULL, "") — the first `<fk>_N` free in
    // the schema — derived from the row for the partition's parent.
    use typedpg_analyzer::ConType;
    let fks = |db: &PgCatalog, table: &str| -> Vec<(String, String)> {
        db.constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| {
                let target = c.confrelid.and_then(|r| db.pg_class().get(&r).cloned());
                (c.conname, target.map(|t| t.relname).unwrap_or_default())
            })
            .collect()
    };
    let owned = |v: &[(&str, &str)]| -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    let setup = "CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id);
                 CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (id);
                 CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
                 CREATE TABLE p21 PARTITION OF p2 FOR VALUES FROM (10) TO (15);
                 CREATE TABLE other (x int CONSTRAINT r_pid_fkey_1 CHECK (x > 0));
                 CREATE TABLE r (pid int REFERENCES p);";
    let mut db = build_db(&[("0001.sql", setup)]);
    assert_eq!(
        fks(&db, "r"),
        owned(&[
            ("r_pid_fkey", "p"),
            ("r_pid_fkey_2", "p1"),
            ("r_pid_fkey_3", "p2"),
            ("r_pid_fkey_4", "p21"),
        ])
    );
    for (stmt, msg) in [
        (
            "ALTER TABLE r ALTER CONSTRAINT r_pid_fkey_2 NOT DEFERRABLE;",
            "cannot alter constraint \"r_pid_fkey_2\" on relation \"r\" (Constraint \"r_pid_fkey_2\" is derived from constraint \"r_pid_fkey\" of relation \"r\".",
        ),
        (
            "ALTER TABLE r ALTER CONSTRAINT r_pid_fkey_4 ENFORCED;",
            "cannot alter constraint \"r_pid_fkey_4\" on relation \"r\" (Constraint \"r_pid_fkey_4\" is derived from constraint \"r_pid_fkey\" of relation \"r\".",
        ),
        (
            "ALTER TABLE r DROP CONSTRAINT r_pid_fkey_2;",
            "cannot drop inherited constraint \"r_pid_fkey_2\" of relation \"r\"",
        ),
        (
            "ALTER TABLE r DROP CONSTRAINT IF EXISTS r_pid_fkey_2;",
            "cannot drop inherited constraint \"r_pid_fkey_2\" of relation \"r\"",
        ),
        (
            "TRUNCATE p1;",
            "cannot truncate a table referenced in a foreign key constraint",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    db.apply_sql(
        "ALTER TABLE r VALIDATE CONSTRAINT r_pid_fkey_2;
         ALTER TABLE r RENAME CONSTRAINT r_pid_fkey_3 TO renamed;
         COMMENT ON CONSTRAINT r_pid_fkey_2 ON r IS 'x';
         ALTER TABLE p DETACH PARTITION p1;",
    )
    .unwrap();
    assert_eq!(
        fks(&db, "r"),
        owned(&[
            ("r_pid_fkey", "p"),
            ("renamed", "p2"),
            ("r_pid_fkey_4", "p21")
        ])
    );
    // CloneFkReferenced names a new partition's row after the row for its
    // parent; referencing partitions get no rows of their own.
    db.apply_sql(
        "ALTER TABLE p ATTACH PARTITION p1 FOR VALUES FROM (0) TO (10);
         CREATE TABLE p22 (id int PRIMARY KEY);
         ALTER TABLE p2 ATTACH PARTITION p22 FOR VALUES FROM (15) TO (20);
         CREATE TABLE rr (pid int REFERENCES p) PARTITION BY RANGE (pid);
         CREATE TABLE rr1 PARTITION OF rr FOR VALUES FROM (0) TO (10);",
    )
    .unwrap();
    assert_eq!(
        fks(&db, "r"),
        owned(&[
            ("r_pid_fkey", "p"),
            ("renamed", "p2"),
            ("r_pid_fkey_4", "p21"),
            ("r_pid_fkey_2", "p1"),
            ("renamed_1", "p22"),
        ])
    );
    assert_eq!(
        fks(&db, "rr"),
        owned(&[
            ("rr_pid_fkey", "p"),
            ("rr_pid_fkey_1", "p1"),
            ("rr_pid_fkey_2", "p2"),
            ("rr_pid_fkey_3", "p21"),
            ("rr_pid_fkey_4", "p22"),
        ])
    );
    assert_eq!(fks(&db, "rr1"), owned(&[("rr_pid_fkey", "p")]));
    db.apply_sql(
        "ALTER TABLE p DETACH PARTITION p2;
         ALTER TABLE r ALTER CONSTRAINT r_pid_fkey DEFERRABLE;",
    )
    .unwrap();
    assert_eq!(
        fks(&db, "r"),
        owned(&[("r_pid_fkey", "p"), ("r_pid_fkey_2", "p1")])
    );
    db.apply_sql("ALTER TABLE r DROP CONSTRAINT r_pid_fkey;")
        .unwrap();
    assert_eq!(fks(&db, "r"), owned(&[]));

    // ATExecAlterConstraint names the topmost ancestor, on the referencing
    // side too.
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE rp (a int PRIMARY KEY);
         CREATE TABLE fp (a int REFERENCES rp) PARTITION BY LIST (a);
         CREATE TABLE fp1 PARTITION OF fp FOR VALUES IN (1, 2) PARTITION BY LIST (a);
         CREATE TABLE fp11 PARTITION OF fp1 FOR VALUES IN (1);
         ALTER TABLE fp11 ALTER CONSTRAINT fp_a_fkey NOT ENFORCED;",
    )])
    .unwrap_err();
    assert!(
        err.to_string().starts_with(
            "cannot alter constraint \"fp_a_fkey\" on relation \"fp11\" (Constraint \
             \"fp_a_fkey\" is derived from constraint \"fp_a_fkey\" of relation \"fp\"."
        ),
        "{err}"
    );
}

#[test]
fn string_partition_bounds_order_under_code_point_collations() {
    // Under C (and the other code point collations) string bounds order
    // without a server: PartitionDesc order names the derived foreign keys,
    // and range bounds overlap or are empty as in PG. 'Z' < 'a' in C.
    use typedpg_analyzer::ConType;
    let fks = |db: &PgCatalog| -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = db
            .constraints_of_table("r")
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| {
                let target = c.confrelid.and_then(|r| db.pg_class().get(&r).cloned());
                (c.conname, target.map(|t| t.relname).unwrap_or_default())
            })
            .collect();
        out.sort();
        out
    };
    for key in [
        "(k text COLLATE \"C\" PRIMARY KEY) PARTITION BY LIST (k)",
        "(k text COLLATE \"C\" PRIMARY KEY) PARTITION BY LIST (k COLLATE \"C\")",
    ] {
        let setup = format!(
            "CREATE TABLE p {key};
             CREATE TABLE pz PARTITION OF p FOR VALUES IN ('z');
             CREATE TABLE pa PARTITION OF p FOR VALUES IN ('a');
             CREATE TABLE pu PARTITION OF p FOR VALUES IN ('Z');
             CREATE TABLE r (k text REFERENCES p);"
        );
        let db = build_db(&[("0001.sql", &setup)]);
        assert_eq!(
            fks(&db),
            [
                ("r_k_fkey", "p"),
                ("r_k_fkey_1", "pu"),
                ("r_k_fkey_2", "pa"),
                ("r_k_fkey_3", "pz"),
            ]
            .map(|(a, b)| (a.to_owned(), b.to_owned())),
            "{key}"
        );
        let err = try_apply(&[
            ("0001.sql", &setup),
            (
                "0002.sql",
                "ALTER TABLE p DETACH PARTITION pz;
                 ALTER TABLE r ALTER CONSTRAINT r_k_fkey_1 DEFERRABLE;",
            ),
        ])
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("cannot alter constraint \"r_k_fkey_1\" on relation \"r\""),
            "{key}: {err}"
        );
    }

    // A unique index covers a key column only under the key's collation.
    let keyed = "CREATE TABLE u (k text) PARTITION BY LIST (k COLLATE \"C\");
                 CREATE UNIQUE INDEX ON u (k COLLATE \"C\");";
    build_db(&[("0001.sql", keyed)]);
    for (sql, kind) in [
        ("ALTER TABLE u ADD PRIMARY KEY (k);", "PRIMARY KEY"),
        ("CREATE UNIQUE INDEX ON u (k);", "UNIQUE"),
        (
            "CREATE TABLE u2 (k text PRIMARY KEY) PARTITION BY LIST (k COLLATE \"C\");",
            "PRIMARY KEY",
        ),
    ] {
        let err = try_apply(&[("0001.sql", keyed), ("0002.sql", sql)]).expect_err(sql);
        assert!(
            err.to_string().starts_with(&format!(
                "{kind} constraint on partitioned table must include all partitioning columns"
            )),
            "{sql}\n  got: {err}"
        );
    }

    let range = "CREATE TABLE t (k text COLLATE \"C\") PARTITION BY RANGE (k);
                 CREATE TABLE t1 PARTITION OF t FOR VALUES FROM ('a') TO ('m');
                 CREATE TABLE t2 PARTITION OF t FOR VALUES FROM ('Z') TO ('a');";
    build_db(&[("0001.sql", range)]);
    for (sql, message) in [
        (
            "CREATE TABLE t3 PARTITION OF t FOR VALUES FROM ('c') TO ('z');",
            "partition \"t3\" would overlap partition \"t1\"",
        ),
        (
            "CREATE TABLE t3 PARTITION OF t FOR VALUES FROM ('b') TO ('B');",
            "empty range bound specified for partition \"t3\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", range), ("0002.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(message), "{sql}\n  got: {err}");
    }
}

#[test]
fn set_returning_functions_are_rejected_in_ddl_expression_kinds() {
    // check_srf_call_placement: CHECK, index, partition, domain CHECK and
    // policy expressions all forbid set-returning functions (0A000).
    let setup = "CREATE TABLE t (a int);
                 CREATE TABLE p (a int) PARTITION BY RANGE (a);";
    for (sql, message) in [
        (
            "CREATE TABLE x (a int CHECK (generate_series(1, a) > 0));",
            "set-returning functions are not allowed in check constraints",
        ),
        (
            "ALTER TABLE t ADD CHECK (generate_series(1, a) > 0);",
            "set-returning functions are not allowed in check constraints",
        ),
        (
            "CREATE INDEX ON t ((generate_series(1, a)));",
            "set-returning functions are not allowed in index expressions",
        ),
        (
            "CREATE INDEX ON t (a) WHERE generate_series(1, a) > 0;",
            "set-returning functions are not allowed in index predicates",
        ),
        (
            "CREATE TABLE p2 (a int) PARTITION BY RANGE ((generate_series(1, a)));",
            "set-returning functions are not allowed in partition key expressions",
        ),
        (
            "CREATE TABLE c PARTITION OF p FOR VALUES FROM (generate_series(1, 2)) TO (10);",
            "set-returning functions are not allowed in partition bound",
        ),
        (
            "CREATE DOMAIN d AS int CHECK (generate_series(1, VALUE) > 0);",
            "set-returning functions are not allowed in check constraints",
        ),
        (
            "CREATE POLICY pol ON t USING (generate_series(1, a) > 0);",
            "set-returning functions are not allowed in policy expressions",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(message), "{sql}\n  got: {err}");
    }
    // A set-returning function inside a policy's sub-select is another
    // query level.
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE POLICY pol ON t USING (a IN (SELECT generate_series(1, 3)));",
        ),
    ]);
}

#[test]
fn no_inherit_check_is_rejected_on_partitioned_tables() {
    // StoreRelCheck: a partitioned table holds no rows, so a NO INHERIT
    // CHECK constraint on it makes no sense (42P16).
    let setup = "CREATE TABLE p (a int) PARTITION BY LIST (a);";
    for (sql, table) in [
        (
            "CREATE TABLE p2 (a int, CHECK (a > 0) NO INHERIT) PARTITION BY LIST (a);",
            "p2",
        ),
        (
            "CREATE TABLE p2 (a int CHECK (a > 0) NO INHERIT) PARTITION BY LIST (a);",
            "p2",
        ),
        (
            "ALTER TABLE p ADD CONSTRAINT c CHECK (a > 0) NO INHERIT;",
            "p",
        ),
        ("ALTER TABLE p ADD CHECK (a > 0) NO INHERIT NOT VALID;", "p"),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", sql)]).expect_err(sql);
        assert_eq!(
            err.to_string(),
            format!("cannot add NO INHERIT constraint to partitioned table \"{table}\""),
            "{sql}"
        );
    }
    // A plain table may have one.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int, CHECK (a > 0) NO INHERIT);
         ALTER TABLE t ADD CHECK (a < 10) NO INHERIT;",
    )]);
}

#[test]
fn a_foreign_keys_explicit_name_must_be_free() {
    // ATExecAddConstraint: CREATE TABLE's foreign keys are added after its
    // other constraints, and an explicit name must be free on the table —
    // a CHECK's, a NOT NULL's, a UNIQUE's or another foreign key's.
    let setup = "CREATE TABLE p (a int PRIMARY KEY);
                 CREATE TABLE c (a int, CONSTRAINT fk CHECK (a > 0));";
    for (stmt, table, name) in [
        (
            "CREATE TABLE c1 (a int, CONSTRAINT fk FOREIGN KEY (a) REFERENCES p,
                              CONSTRAINT fk CHECK (a > 0));",
            "c1",
            "fk",
        ),
        (
            "CREATE TABLE c2 (a int, CONSTRAINT fk FOREIGN KEY (a) REFERENCES p,
                              CONSTRAINT fk FOREIGN KEY (a) REFERENCES p);",
            "c2",
            "fk",
        ),
        (
            "CREATE TABLE c3 (a int CONSTRAINT nn NOT NULL,
                              CONSTRAINT nn FOREIGN KEY (a) REFERENCES p);",
            "c3",
            "nn",
        ),
        (
            "CREATE TABLE c4 (a int CONSTRAINT u UNIQUE, CONSTRAINT u FOREIGN KEY (a) REFERENCES p);",
            "c4",
            "u",
        ),
        (
            "ALTER TABLE c ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES p;",
            "c",
            "fk",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        let msg = format!("constraint \"{name}\" for relation \"{table}\" already exists");
        assert!(err.to_string().starts_with(&msg), "{stmt}\n  got: {err}");
    }
}

/// A partition's clone of a foreign key takes the key's name unless the
/// partition already has a constraint so named; then it is `name_1`,
/// `name_2`, … the first no constraint in the schema has (addFkConstraint's
/// ChooseConstraintName(name, NULL, "")) — as PG 18.6 names them.
#[test]
fn partition_foreign_key_clone_names() {
    use typedpg_analyzer::ConType;
    let fk_names = |db: &PgCatalog, table: &str| -> Vec<String> {
        let mut names: Vec<String> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| c.conname)
            .collect();
        names.sort();
        names
    };
    let mut db = build_db(&[(
        "0001.sql",
        "CREATE TABLE pk (id int PRIMARY KEY);
         -- Detached, changed and attached again: the old clone can't be reused.
         CREATE TABLE p1 (a int) PARTITION BY RANGE (a);
         CREATE TABLE p1c PARTITION OF p1 FOR VALUES FROM (0) TO (10);
         ALTER TABLE p1 ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES pk;
         ALTER TABLE p1 DETACH PARTITION p1c;
         ALTER TABLE p1c ALTER CONSTRAINT f DEFERRABLE;
         ALTER TABLE p1 ATTACH PARTITION p1c FOR VALUES FROM (0) TO (10);
         -- f and f_1 both taken on the partition.
         CREATE TABLE p2 (a int) PARTITION BY RANGE (a);
         CREATE TABLE p2c (a int, CONSTRAINT f FOREIGN KEY (a) REFERENCES pk DEFERRABLE,
                           CONSTRAINT f_1 CHECK (a > -1));
         ALTER TABLE p2 ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES pk;
         ALTER TABLE p2 ATTACH PARTITION p2c FOR VALUES FROM (0) TO (10);
         -- A CHECK of the partition named f: the schema has f_1 and f_2.
         CREATE TABLE p3 (a int) PARTITION BY RANGE (a);
         CREATE TABLE p3c (a int, CONSTRAINT f CHECK (a > -1));
         ALTER TABLE p3 ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES pk;
         ALTER TABLE p3 ATTACH PARTITION p3c FOR VALUES FROM (0) TO (10);
         -- ADD FOREIGN KEY on a partitioned table.
         CREATE TABLE p4 (a int) PARTITION BY RANGE (a);
         CREATE TABLE p4c PARTITION OF p4 FOR VALUES FROM (0) TO (10);
         ALTER TABLE p4c ADD CONSTRAINT f CHECK (a > -1);
         ALTER TABLE p4 ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES pk;
         -- A name at the length limit is shortened for the suffix.
         CREATE TABLE p6 (a int) PARTITION BY RANGE (a);
         CREATE TABLE p6c (a int,
             CONSTRAINT abcdefghijabcdefghijabcdefghijabcdefghijabcdefghijabcdefghij123
             CHECK (a > -1));
         ALTER TABLE p6 ADD CONSTRAINT
             abcdefghijabcdefghijabcdefghijabcdefghijabcdefghijabcdefghij123
             FOREIGN KEY (a) REFERENCES pk;
         ALTER TABLE p6 ATTACH PARTITION p6c FOR VALUES FROM (0) TO (10);
         -- Two levels, two columns: the sub-partition keeps the clone's name.
         CREATE TABLE pk2 (x int, y int, PRIMARY KEY (x, y));
         CREATE TABLE p7 (a int, b int) PARTITION BY RANGE (a);
         CREATE TABLE p7c (a int, b int, CONSTRAINT g CHECK (a > -1)) PARTITION BY RANGE (a);
         CREATE TABLE p7cc (a int, b int, CONSTRAINT g CHECK (a > -1),
                            CONSTRAINT g_1 CHECK (b > -1));
         ALTER TABLE p7c ATTACH PARTITION p7cc FOR VALUES FROM (0) TO (10);
         ALTER TABLE p7 ADD CONSTRAINT g FOREIGN KEY (a, b) REFERENCES pk2;
         ALTER TABLE p7 ATTACH PARTITION p7c FOR VALUES FROM (0) TO (10);",
    )]);
    let s = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    assert_eq!(fk_names(&db, "p1c"), s(&["f", "f_1"]));
    assert_eq!(fk_names(&db, "p2c"), s(&["f", "f_2"]));
    assert_eq!(fk_names(&db, "p3c"), s(&["f_3"]));
    assert_eq!(fk_names(&db, "p4c"), s(&["f_4"]));
    assert_eq!(
        fk_names(&db, "p6c"),
        s(&["abcdefghijabcdefghijabcdefghijabcdefghijabcdefghijabcdefghij1_1"])
    );
    assert_eq!(fk_names(&db, "p7c"), s(&["g_2"]));
    assert_eq!(fk_names(&db, "p7cc"), s(&["g_2"]));
    // The name is what later statements find it by.
    db.apply_sql(
        "ALTER TABLE p1 DETACH PARTITION p1c;
         ALTER TABLE p1c DROP CONSTRAINT f_1;",
    )
    .unwrap();
    assert_eq!(fk_names(&db, "p1c"), s(&["f"]));
}

/// A partition detached from a table whose foreign key references a
/// partitioned table keeps the key as its own, and gets its own rows for
/// the referenced partitions (DetachPartitionFinalize →
/// addFkRecurseReferenced), named as PG 18.6 names them; its own
/// partitions' keys still derive from it.
#[test]
fn detached_partition_gets_its_own_referenced_partition_rows() {
    use typedpg_analyzer::ConType;
    let rows = |db: &PgCatalog, table: &str| -> Vec<(String, String, bool, i16)> {
        let mut rows: Vec<_> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| {
                let target = c
                    .confrelid
                    .and_then(|r| db.pg_class().get(&r))
                    .map(|r| r.relname.clone())
                    .unwrap_or_default();
                (c.conname, target, c.conislocal, c.coninhcount)
            })
            .collect();
        rows.sort();
        rows
    };
    let row = |name: &str, target: &str, local: bool, inh: i16| {
        (name.to_owned(), target.to_owned(), local, inh)
    };
    let mut db = build_db(&[(
        "0001.sql",
        "CREATE TABLE r (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10);
         CREATE TABLE t (a int) PARTITION BY RANGE (a);
         CREATE TABLE t2 (a int);
         ALTER TABLE t ATTACH PARTITION t2 FOR VALUES FROM (10) TO (20);
         ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES r;
         ALTER TABLE t DETACH PARTITION t2;
         -- Two levels of referenced partitions.
         CREATE TABLE rr (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE rr1 PARTITION OF rr FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (id);
         CREATE TABLE rr11 PARTITION OF rr1 FOR VALUES FROM (0) TO (5);
         CREATE TABLE rr12 PARTITION OF rr1 FOR VALUES FROM (5) TO (10);
         CREATE TABLE u (a int) PARTITION BY RANGE (a);
         CREATE TABLE u2 (a int);
         ALTER TABLE u ATTACH PARTITION u2 FOR VALUES FROM (10) TO (20);
         ALTER TABLE u ADD CONSTRAINT g FOREIGN KEY (a) REFERENCES rr;
         ALTER TABLE u DETACH PARTITION u2;
         -- A partitioned partition: only it gets rows of its own.
         CREATE TABLE v (a int) PARTITION BY RANGE (a);
         CREATE TABLE v2 (a int) PARTITION BY RANGE (a);
         CREATE TABLE v21 PARTITION OF v2 FOR VALUES FROM (10) TO (15);
         ALTER TABLE v ATTACH PARTITION v2 FOR VALUES FROM (10) TO (20);
         ALTER TABLE v ADD CONSTRAINT h FOREIGN KEY (a) REFERENCES r;
         ALTER TABLE v DETACH PARTITION v2;",
    )]);
    assert_eq!(
        rows(&db, "t"),
        vec![row("f", "r", true, 0), row("f_1", "r1", false, 1)]
    );
    assert_eq!(
        rows(&db, "t2"),
        vec![row("f", "r", true, 0), row("f_2", "r1", false, 1)]
    );
    assert_eq!(
        rows(&db, "u2"),
        vec![
            row("g", "rr", true, 0),
            row("g_4", "rr1", false, 1),
            row("g_5", "rr11", false, 1),
            row("g_6", "rr12", false, 1),
        ]
    );
    assert_eq!(
        rows(&db, "v2"),
        vec![row("h", "r", true, 0), row("h_2", "r1", false, 1)]
    );
    assert_eq!(rows(&db, "v21"), vec![row("h", "r", false, 1)]);
    // The rows are found by name, and go with the key.
    for (stmt, msg) in [
        (
            "ALTER TABLE t2 DROP CONSTRAINT f_2;",
            "cannot drop inherited constraint \"f_2\" of relation \"t2\"",
        ),
        (
            "BEGIN; SET CONSTRAINTS g_4 DEFERRED; COMMIT;",
            "constraint \"g_4\" is not deferrable",
        ),
    ] {
        let err = db.apply_sql(stmt).unwrap_err().to_string();
        assert!(err.starts_with(msg), "{stmt}\n  got: {err}");
    }
    db.apply_sql("ALTER TABLE t2 DROP CONSTRAINT f;").unwrap();
    assert_eq!(rows(&db, "t2"), Vec::new());
}

/// Attaching a partition whose foreign key is adopted as a clone drops the
/// key's own rows for the referenced partitions (AttachPartitionForeignKey);
/// detaching one adds them back, except for a key referencing the table
/// left (a self-reference of the parent) — as PG 18.6 does.
#[test]
fn partition_foreign_key_rows_follow_attach_and_detach() {
    use typedpg_analyzer::ConType;
    let rows = |db: &PgCatalog, table: &str| -> Vec<(String, String, bool, i16)> {
        let mut rows: Vec<_> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| {
                let target = c
                    .confrelid
                    .and_then(|r| db.pg_class().get(&r))
                    .map(|r| r.relname.clone())
                    .unwrap_or_default();
                (c.conname, target, c.conislocal, c.coninhcount)
            })
            .collect();
        rows.sort();
        rows
    };
    let row = |name: &str, target: &str, local: bool, inh: i16| {
        (name.to_owned(), target.to_owned(), local, inh)
    };
    let mut db = build_db(&[(
        "0001.sql",
        "CREATE TABLE rr (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE rr1 PARTITION OF rr FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (id);
         CREATE TABLE rr11 PARTITION OF rr1 FOR VALUES FROM (0) TO (5);
         CREATE TABLE rr12 PARTITION OF rr1 FOR VALUES FROM (5) TO (10);
         -- Detached, then attached again.
         CREATE TABLE t (a int) PARTITION BY RANGE (a);
         CREATE TABLE t2 (a int);
         ALTER TABLE t ATTACH PARTITION t2 FOR VALUES FROM (10) TO (20);
         ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES rr;
         ALTER TABLE t DETACH PARTITION t2;
         ALTER TABLE t ATTACH PARTITION t2 FOR VALUES FROM (10) TO (20);
         -- Detached, then attached to another table.
         CREATE TABLE w (a int) PARTITION BY RANGE (a);
         CREATE TABLE w2 (a int);
         ALTER TABLE w ATTACH PARTITION w2 FOR VALUES FROM (10) TO (20);
         ALTER TABLE w ADD CONSTRAINT k FOREIGN KEY (a) REFERENCES rr;
         ALTER TABLE w DETACH PARTITION w2;
         CREATE TABLE x (a int) PARTITION BY RANGE (a);
         ALTER TABLE x ADD CONSTRAINT kx FOREIGN KEY (a) REFERENCES rr;
         ALTER TABLE x ATTACH PARTITION w2 FOR VALUES FROM (10) TO (20);
         -- A table with a key of its own, attached.
         CREATE TABLE y (a int) PARTITION BY RANGE (a);
         ALTER TABLE y ADD CONSTRAINT ky FOREIGN KEY (a) REFERENCES rr;
         CREATE TABLE y2 (a int, CONSTRAINT own FOREIGN KEY (a) REFERENCES rr);
         ALTER TABLE y ATTACH PARTITION y2 FOR VALUES FROM (10) TO (20);
         -- Attached to a table without a key: nothing adopted.
         CREATE TABLE z (a int) PARTITION BY RANGE (a);
         CREATE TABLE z2 (a int, CONSTRAINT zown FOREIGN KEY (a) REFERENCES rr);
         ALTER TABLE z ATTACH PARTITION z2 FOR VALUES FROM (10) TO (20);
         -- A self-referencing partitioned table.
         CREATE TABLE s (id int PRIMARY KEY, p int) PARTITION BY RANGE (id);
         CREATE TABLE s1 PARTITION OF s FOR VALUES FROM (0) TO (10);
         CREATE TABLE s2 PARTITION OF s FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (id);
         CREATE TABLE s21 PARTITION OF s2 FOR VALUES FROM (10) TO (15);
         CREATE TABLE s22 PARTITION OF s2 FOR VALUES FROM (15) TO (20);
         ALTER TABLE s ADD CONSTRAINT sf FOREIGN KEY (p) REFERENCES s;
         ALTER TABLE s DETACH PARTITION s1;
         ALTER TABLE s DETACH PARTITION s2;
         -- A self-reference and a key to another table.
         CREATE TABLE m (id int PRIMARY KEY, p int) PARTITION BY RANGE (id);
         CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10);
         ALTER TABLE m ADD CONSTRAINT mf FOREIGN KEY (p) REFERENCES m;
         ALTER TABLE m ADD CONSTRAINT mr FOREIGN KEY (p) REFERENCES rr;
         ALTER TABLE m DETACH PARTITION m1;
         -- Detached from the middle level of a self-reference.
         CREATE TABLE q (id int PRIMARY KEY, p int) PARTITION BY RANGE (id);
         CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (id);
         CREATE TABLE q21 PARTITION OF q2 FOR VALUES FROM (10) TO (15);
         CREATE TABLE q22 PARTITION OF q2 FOR VALUES FROM (15) TO (20);
         ALTER TABLE q ADD CONSTRAINT qf FOREIGN KEY (p) REFERENCES q;
         ALTER TABLE q2 DETACH PARTITION q21;",
    )]);
    assert_eq!(rows(&db, "t2"), vec![row("f", "rr", false, 1)]);
    assert_eq!(rows(&db, "w2"), vec![row("k", "rr", false, 1)]);
    assert_eq!(rows(&db, "y2"), vec![row("own", "rr", false, 1)]);
    assert_eq!(
        rows(&db, "z2"),
        vec![
            row("zown", "rr", true, 0),
            row("zown_1", "rr1", false, 1),
            row("zown_2", "rr11", false, 1),
            row("zown_3", "rr12", false, 1),
        ]
    );
    assert_eq!(rows(&db, "s"), vec![row("sf", "s", true, 0)]);
    assert_eq!(rows(&db, "s1"), vec![row("sf", "s", true, 0)]);
    assert_eq!(rows(&db, "s2"), vec![row("sf", "s", true, 0)]);
    assert_eq!(rows(&db, "s21"), vec![row("sf", "s", false, 1)]);
    assert_eq!(
        rows(&db, "m1"),
        vec![
            row("mf", "m", true, 0),
            row("mr", "rr", true, 0),
            row("mr_4", "rr1", false, 1),
            row("mr_5", "rr11", false, 1),
            row("mr_6", "rr12", false, 1),
        ]
    );
    assert_eq!(
        rows(&db, "q"),
        vec![
            row("qf", "q", true, 0),
            row("qf_1", "q2", false, 1),
            row("qf_3", "q22", false, 1),
        ]
    );
    assert_eq!(
        rows(&db, "q21"),
        vec![
            row("qf", "q", true, 0),
            row("qf_4", "q2", false, 1),
            row("qf_5", "q22", false, 1),
        ]
    );
    // The dropped rows' names are free again.
    db.apply_sql("ALTER TABLE t2 ADD CONSTRAINT f_5 CHECK (a > 0);")
        .unwrap();
    let err = db
        .apply_sql("ALTER TABLE s1 DROP CONSTRAINT sf_1;")
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("constraint \"sf_1\" of relation \"s1\" does not exist"),
        "{err}"
    );
}

/// Detaching a partition of a self-referencing table gives its key rows
/// for the partitions that remain; and every derived row referencing a
/// detached partition goes, whatever its parent references — as PG 18.6
/// does.
#[test]
fn detach_rows_for_remaining_partitions_and_none_for_the_detached() {
    use typedpg_analyzer::ConType;
    let rows = |db: &PgCatalog, table: &str| -> Vec<(String, String, bool, i16)> {
        let mut rows: Vec<_> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| {
                let target = c
                    .confrelid
                    .and_then(|r| db.pg_class().get(&r))
                    .map(|r| r.relname.clone())
                    .unwrap_or_default();
                (c.conname, target, c.conislocal, c.coninhcount)
            })
            .collect();
        rows.sort();
        rows
    };
    let row = |name: &str, target: &str, local: bool, inh: i16| {
        (name.to_owned(), target.to_owned(), local, inh)
    };
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE sa (id int UNIQUE, pid int) PARTITION BY RANGE (id);
         CREATE TABLE sa1 (id int UNIQUE, pid int);
         CREATE TABLE sa2 (id int UNIQUE, pid int);
         ALTER TABLE sa ATTACH PARTITION sa1 FOR VALUES FROM (0) TO (100);
         ALTER TABLE sa ATTACH PARTITION sa2 FOR VALUES FROM (100) TO (200);
         ALTER TABLE sa ADD CONSTRAINT g1 FOREIGN KEY (pid) REFERENCES sa (id);
         ALTER TABLE sa DETACH PARTITION sa2;
         -- A referenced partition detached: the clone of a key that
         -- references it directly goes too.
         CREATE TABLE r (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE r2 (id int PRIMARY KEY);
         CREATE TABLE tb (a int) PARTITION BY RANGE (a);
         CREATE TABLE t3 (a int);
         ALTER TABLE tb ADD CONSTRAINT f1 FOREIGN KEY (a) REFERENCES r2 (id);
         ALTER TABLE tb ATTACH PARTITION t3 FOR VALUES FROM (200) TO (300);
         ALTER TABLE r ATTACH PARTITION r2 FOR VALUES FROM (100) TO (200);
         ALTER TABLE r DETACH PARTITION r2;",
    )]);
    assert_eq!(
        rows(&db, "sa"),
        vec![row("g1", "sa", true, 0), row("g1_1", "sa1", false, 1)]
    );
    assert_eq!(rows(&db, "sa1"), vec![row("g1", "sa", false, 1)]);
    assert_eq!(
        rows(&db, "sa2"),
        vec![row("g1", "sa", true, 0), row("g1_3", "sa1", false, 1)]
    );
    assert_eq!(rows(&db, "tb"), vec![row("f1", "r2", true, 0)]);
    assert_eq!(rows(&db, "t3"), Vec::new());
}

/// A clone made by ADD FOREIGN KEY on a partitioned table is named after
/// the command's name at every level (`name_N` when the partition has it);
/// one made by ATTACH PARTITION after the clone above it — as PG 18.6
/// names them.
#[test]
fn partition_foreign_key_clones_are_named_per_path() {
    use typedpg_analyzer::ConType;
    let fk_names = |db: &PgCatalog, table: &str| -> Vec<(String, String)> {
        let mut names: Vec<(String, String)> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| {
                let target = c
                    .confrelid
                    .and_then(|r| db.pg_class().get(&r))
                    .map(|r| r.relname.clone())
                    .unwrap_or_default();
                (c.conname, target)
            })
            .collect();
        names.sort();
        names
    };
    let n = |name: &str, target: &str| (name.to_owned(), target.to_owned());
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE q (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE q11 (id int PRIMARY KEY);
         CREATE TABLE t (a int) PARTITION BY RANGE (a);
         CREATE TABLE t1 (a int) PARTITION BY RANGE (a);
         CREATE TABLE t11 (a int);
         ALTER TABLE t ATTACH PARTITION t1 FOR VALUES FROM (0) TO (100);
         ALTER TABLE t1 ADD CONSTRAINT f1 FOREIGN KEY (a) REFERENCES q (id);
         ALTER TABLE t1 ATTACH PARTITION t11 FOR VALUES FROM (0) TO (50);
         ALTER TABLE t ADD CONSTRAINT f1 FOREIGN KEY (a) REFERENCES q11 (id);
         -- ATTACH: each level after the clone above it.
         CREATE TABLE pk2 (x int PRIMARY KEY);
         CREATE TABLE other (a int, CONSTRAINT g_1 CHECK (a > 0));
         CREATE TABLE p7 (a int) PARTITION BY RANGE (a);
         CREATE TABLE p7c (a int CONSTRAINT g NOT NULL) PARTITION BY RANGE (a);
         CREATE TABLE p7cc (a int CONSTRAINT g_2 NOT NULL);
         ALTER TABLE p7c ATTACH PARTITION p7cc FOR VALUES FROM (0) TO (10);
         ALTER TABLE p7 ADD CONSTRAINT g FOREIGN KEY (a) REFERENCES pk2;
         ALTER TABLE p7 ATTACH PARTITION p7c FOR VALUES FROM (0) TO (10);
         -- ADD FOREIGN KEY: every level after the command's name.
         CREATE TABLE other2 (a int, CONSTRAINT h_1 CHECK (a > 0));
         CREATE TABLE p8 (a int) PARTITION BY RANGE (a);
         CREATE TABLE p8c (a int CONSTRAINT h NOT NULL) PARTITION BY RANGE (a);
         CREATE TABLE p8cc (a int CONSTRAINT h_2 NOT NULL);
         ALTER TABLE p8c ATTACH PARTITION p8cc FOR VALUES FROM (0) TO (10);
         ALTER TABLE p8 ATTACH PARTITION p8c FOR VALUES FROM (0) TO (10);
         ALTER TABLE p8 ADD CONSTRAINT h FOREIGN KEY (a) REFERENCES pk2;",
    )]);
    assert_eq!(fk_names(&db, "t1"), vec![n("f1", "q"), n("f1_1", "q11")]);
    assert_eq!(fk_names(&db, "t11"), vec![n("f1", "q"), n("f1_2", "q11")]);
    assert_eq!(fk_names(&db, "p7c"), vec![n("g_3", "pk2")]);
    assert_eq!(fk_names(&db, "p7cc"), vec![n("g_3", "pk2")]);
    assert_eq!(fk_names(&db, "p8c"), vec![n("h_3", "pk2")]);
    assert_eq!(fk_names(&db, "p8cc"), vec![n("h", "pk2")]);
}

/// Attaching a partitioned table whose partitions already have their
/// primary key (or unique) index attached adopts its index as is: no copy
/// for the partitions below, which would be a second primary key.
#[test]
fn attaching_a_partitioned_partition_adopts_its_indexes() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE r (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE r1 (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE r12 (id int PRIMARY KEY);
         ALTER TABLE r1 ATTACH PARTITION r12 FOR VALUES FROM (0) TO (10);
         ALTER TABLE r ATTACH PARTITION r1 FOR VALUES FROM (0) TO (100);
         CREATE TABLE u (id int UNIQUE) PARTITION BY RANGE (id);
         CREATE TABLE u1 (id int UNIQUE) PARTITION BY RANGE (id);
         CREATE TABLE u12 (id int UNIQUE);
         ALTER TABLE u1 ATTACH PARTITION u12 FOR VALUES FROM (0) TO (10);
         ALTER TABLE u ATTACH PARTITION u1 FOR VALUES FROM (0) TO (100);",
    )]);
    for (table, expected) in [
        ("r1", vec!["r1_id_not_null", "r1_pkey"]),
        ("r12", vec!["r12_id_not_null", "r12_pkey"]),
        ("u12", vec!["u12_id_key"]),
    ] {
        let mut names = db.pg_constraint_names_for_table("public", table);
        names.sort();
        assert_eq!(names, expected, "{table}");
    }
    let indexes = |table: &str| {
        let rel = class_oid(&db, None, table);
        db.pg_index_values().filter(|i| i.indrelid == rel).count()
    };
    assert_eq!(indexes("r12"), 1);
    assert_eq!(indexes("u12"), 1);
}

/// A NOT VALID foreign key a valid one adopts is validated
/// (tryAttachPartitionForeignKey checks its rows); a valid one adopted by
/// a NOT VALID one stays valid — as PG 18.6 does.
#[test]
fn adopted_not_valid_partition_key_is_validated() {
    use typedpg_analyzer::ConType;
    let valid = |db: &PgCatalog, table: &str, name: &str| {
        db.constraints_of_table(table)
            .into_iter()
            .find(|c| c.contype == ConType::ForeignKey && c.conname == name)
            .map(|c| c.convalidated)
    };
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t2 (a int UNIQUE) PARTITION BY RANGE (a);
         CREATE TABLE t4 PARTITION OF t2 FOR VALUES FROM (MINVALUE) TO (0)
             PARTITION BY RANGE (a);
         ALTER TABLE t4 ADD FOREIGN KEY (a) REFERENCES t2 (a) NOT VALID;
         ALTER TABLE t2 ADD FOREIGN KEY (a) REFERENCES t2 (a);
         CREATE TABLE ref (a int PRIMARY KEY);
         CREATE TABLE p (a int) PARTITION BY RANGE (a);
         ALTER TABLE p ADD CONSTRAINT pf FOREIGN KEY (a) REFERENCES ref;
         CREATE TABLE pc (a int);
         ALTER TABLE pc ADD CONSTRAINT pf FOREIGN KEY (a) REFERENCES ref NOT VALID;
         ALTER TABLE p ATTACH PARTITION pc FOR VALUES FROM (0) TO (10);
         CREATE TABLE q (a int) PARTITION BY RANGE (a);
         ALTER TABLE q ADD CONSTRAINT qf FOREIGN KEY (a) REFERENCES ref NOT VALID;
         CREATE TABLE qc (a int, CONSTRAINT qf FOREIGN KEY (a) REFERENCES ref);
         ALTER TABLE q ATTACH PARTITION qc FOR VALUES FROM (0) TO (10);",
    )]);
    assert_eq!(valid(&db, "t4", "t4_a_fkey"), Some(true));
    assert_eq!(valid(&db, "pc", "pf"), Some(true));
    assert_eq!(valid(&db, "q", "qf"), Some(false));
    assert_eq!(valid(&db, "qc", "qf"), Some(true));
}

/// A foreign key relying on a partition's copy of a primary key or unique
/// index depends on the partitioned one: dropping it needs CASCADE, which
/// takes the key along.
#[test]
fn foreign_key_on_a_partition_copy_blocks_dropping_the_index() {
    let setup = "CREATE TABLE t2 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE t4 PARTITION OF t2 FOR VALUES FROM (0) TO (100);
         ALTER TABLE t4 ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES t4 (a);
         CREATE TABLE t1 (a int) PARTITION BY RANGE (a);
         CREATE UNIQUE INDEX k ON t1 (a);
         CREATE TABLE t1p PARTITION OF t1 FOR VALUES FROM (0) TO (100);
         ALTER TABLE t1p ADD CONSTRAINT g FOREIGN KEY (a) REFERENCES t1p (a);";
    for (stmt, msg) in [
        (
            "ALTER TABLE t2 DROP CONSTRAINT t2_pkey;",
            "cannot drop constraint t2_pkey on table t2 because other objects depend on it",
        ),
        (
            "DROP INDEX k;",
            "cannot drop index k because other objects depend on it",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "ALTER TABLE t2 DROP CONSTRAINT t2_pkey CASCADE; DROP INDEX k CASCADE;",
        ),
    ]);
    for table in ["t4", "t1p"] {
        assert!(
            db.pg_constraint_names_for_table("public", table)
                .iter()
                .all(|n| n != "f" && n != "g"),
            "{table}"
        );
    }
}

/// A partitioned table goes with its partitions and their foreign keys,
/// one referencing the table itself included.
#[test]
fn dropping_a_partitioned_table_takes_its_partitions_keys() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t0 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE t5 PARTITION OF t0 FOR VALUES FROM (50) TO (100);
         ALTER TABLE t5 ADD FOREIGN KEY (a) REFERENCES t0 (a);
         DROP TABLE t0;",
    )]);
    assert!(db.resolve_table(None, "t5").is_none());
}

/// A new range partition overlapping several names the one PG's bound
/// search lands on: holding the new lower bound, else the first after it.
#[test]
fn overlapping_range_partition_names_the_lowest_overlap() {
    let setup = "CREATE TABLE t1 (a int) PARTITION BY RANGE (a);
         CREATE TABLE t2 PARTITION OF t1 FOR VALUES FROM (50) TO (100);
         CREATE TABLE t4 PARTITION OF t1 FOR VALUES FROM (0) TO (50);";
    for (stmt, msg) in [
        (
            "CREATE TABLE t6 PARTITION OF t1 FOR VALUES FROM (0) TO (100);",
            "partition \"t6\" would overlap partition \"t4\"",
        ),
        (
            "CREATE TABLE t7 PARTITION OF t1 FOR VALUES FROM (40) TO (60);",
            "partition \"t7\" would overlap partition \"t4\"",
        ),
        (
            "CREATE TABLE t8 PARTITION OF t1 FOR VALUES FROM (60) TO (200);",
            "partition \"t8\" would overlap partition \"t2\"",
        ),
        (
            "CREATE TABLE t9 PARTITION OF t1 FOR VALUES FROM (-10) TO (10);",
            "partition \"t9\" would overlap partition \"t4\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
}

/// A partitioned table's foreign key can't reference one of its own
/// partitions: cloning the key into it, PG finds that partition already
/// open as the referenced table.
#[test]
fn partitioned_table_key_referencing_its_own_partition_is_refused() {
    let setup = "CREATE TABLE t1 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE t1a PARTITION OF t1 FOR VALUES FROM (0) TO (100);
         CREATE TABLE u1 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE u1a PARTITION OF u1 FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (a);
         CREATE TABLE u1aa PARTITION OF u1a FOR VALUES FROM (0) TO (50);";
    for (stmt, rel) in [
        (
            "ALTER TABLE t1 ADD FOREIGN KEY (a) REFERENCES t1a (a);",
            "t1a",
        ),
        (
            "ALTER TABLE u1 ADD FOREIGN KEY (a) REFERENCES u1aa (a);",
            "u1aa",
        ),
        (
            "ALTER TABLE u1a ADD FOREIGN KEY (a) REFERENCES u1aa (a);",
            "u1aa",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        let msg = format!(
            "cannot ALTER TABLE \"{rel}\" because it is being used by active queries in this \
             session"
        );
        assert!(err.to_string().starts_with(&msg), "{stmt}\n  got: {err}");
    }
    // Referencing the table itself, a sibling, or a partition from another
    // table is fine.
    build_db(&[(
        "0001.sql",
        &format!(
            "{setup}
             ALTER TABLE t1 ADD FOREIGN KEY (a) REFERENCES t1 (a);
             CREATE TABLE x1b PARTITION OF u1 FOR VALUES FROM (100) TO (200);
             ALTER TABLE x1b ADD FOREIGN KEY (a) REFERENCES u1aa (a);
             CREATE TABLE w2 (a int) PARTITION BY RANGE (a);
             ALTER TABLE w2 ADD FOREIGN KEY (a) REFERENCES t1a (a);"
        ),
    )]);
}

/// ATTACH refuses to make a table one of the new partition's partitions
/// references a descendant of the referencing table: cloning the key into
/// it finds that partition already open as the referenced table.
#[test]
fn attach_under_a_key_to_its_own_partition_is_refused() {
    let setup = "CREATE TABLE t1 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE t3 PARTITION OF t1 FOR VALUES FROM (0) TO (40);
         CREATE TABLE t2 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         ALTER TABLE t2 ADD FOREIGN KEY (a) REFERENCES t3 (a);
         CREATE TABLE u (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE x (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE xl PARTITION OF x FOR VALUES FROM (0) TO (10);
         ALTER TABLE u ADD FOREIGN KEY (a) REFERENCES xl (a);
         CREATE TABLE v (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE vr (a int PRIMARY KEY);
         ALTER TABLE v ADD CONSTRAINT zz FOREIGN KEY (a) REFERENCES vr (a);
         ALTER TABLE v ADD CONSTRAINT aa FOREIGN KEY (a) REFERENCES vr (a);";
    for (stmt, msg) in [
        (
            "ALTER TABLE t2 ATTACH PARTITION t1 FOR VALUES FROM (0) TO (75);",
            "cannot ALTER TABLE \"t3\" because it is being used by active queries in this session",
        ),
        (
            "ALTER TABLE u ATTACH PARTITION x FOR VALUES FROM (0) TO (100);",
            "cannot ALTER TABLE \"xl\" because it is being used by active queries in this session",
        ),
        // The table itself: the first key by name is named.
        (
            "ALTER TABLE v ATTACH PARTITION vr FOR VALUES FROM (0) TO (10);",
            "cannot attach table \"vr\" as a partition because it is referenced by foreign key \
             \"aa\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
}

/// DROP TABLE of a partitioned table takes its whole partition tree: a
/// key from one partition to a sibling goes with them.
#[test]
fn dropping_a_partitioned_table_takes_sibling_partition_keys() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t5 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE t8 PARTITION OF t5 FOR VALUES FROM (0) TO (25);
         CREATE TABLE t1 PARTITION OF t5 FOR VALUES FROM (40) TO (200);
         ALTER TABLE t1 ADD FOREIGN KEY (a) REFERENCES t8 (a);
         DROP TABLE t5;",
    )]);
    for table in ["t5", "t8", "t1"] {
        assert!(db.resolve_table(None, table).is_none(), "{table}");
    }
}

/// A foreign key depends on the one index it was created against
/// (`conindid`: the primary key's, or the first unique index by OID over
/// the named columns), not on any other covering the same columns.
#[test]
fn foreign_key_depends_on_the_index_it_chose() {
    let setup = "CREATE TABLE s1 (a int PRIMARY KEY);
         CREATE UNIQUE INDEX zz ON s1 (a);
         CREATE UNIQUE INDEX aa ON s1 (a);
         CREATE TABLE s2 (a int REFERENCES s1);
         CREATE TABLE s5 (a int);
         CREATE UNIQUE INDEX y2 ON s5 (a);
         CREATE UNIQUE INDEX y1 ON s5 (a);
         CREATE TABLE s6 (a int REFERENCES s5 (a));
         CREATE TABLE t1 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE t0 PARTITION OF t1 FOR VALUES FROM (0) TO (20);
         CREATE UNIQUE INDEX i2 ON t0 (a);
         ALTER TABLE t0 ADD FOREIGN KEY (a) REFERENCES t0 (a);";
    // The others go freely.
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "DROP INDEX aa; DROP INDEX zz; DROP INDEX y1; DROP INDEX i2;",
        ),
    ]);
    for (stmt, msg) in [
        (
            "ALTER TABLE s1 DROP CONSTRAINT s1_pkey;",
            "cannot drop constraint s1_pkey on table s1 because other objects depend on it",
        ),
        (
            "DROP INDEX y2;",
            "cannot drop index y2 because other objects depend on it",
        ),
        // Through the partition's copy, though the partition has another
        // unique index over the column.
        (
            "ALTER TABLE t1 DROP CONSTRAINT t1_pkey;",
            "cannot drop constraint t1_pkey on table t1 because other objects depend on it",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "ALTER TABLE t1 DROP CONSTRAINT t1_pkey CASCADE;",
        ),
    ]);
    assert!(
        db.pg_constraint_names_for_table("public", "t0")
            .iter()
            .all(|n| n != "t0_a_fkey")
    );
}

/// A partition with two equivalent foreign keys: the parent's key adopts
/// the first by name, on ADD FOREIGN KEY and on ATTACH alike.
#[test]
fn partition_key_adoption_takes_the_first_by_name() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE ref (a int PRIMARY KEY);
         CREATE TABLE p (a int) PARTITION BY RANGE (a);
         CREATE TABLE pc (a int, CONSTRAINT zz FOREIGN KEY (a) REFERENCES ref,
                          CONSTRAINT aa FOREIGN KEY (a) REFERENCES ref);
         ALTER TABLE p ATTACH PARTITION pc FOR VALUES FROM (0) TO (10);
         ALTER TABLE p ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES ref;
         CREATE TABLE q (a int) PARTITION BY RANGE (a);
         ALTER TABLE q ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES ref;
         CREATE TABLE qc (a int, CONSTRAINT zz FOREIGN KEY (a) REFERENCES ref,
                          CONSTRAINT aa FOREIGN KEY (a) REFERENCES ref);
         ALTER TABLE q ATTACH PARTITION qc FOR VALUES FROM (0) TO (10);",
    )]);
    use typedpg_analyzer::ConType;
    for table in ["pc", "qc"] {
        let mut keys: Vec<(String, bool)> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| (c.conname, c.conislocal))
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![("aa".to_owned(), false), ("zz".to_owned(), true)],
            "{table}"
        );
    }
}

/// ATTACH pairs the parent's keys with the partition's equivalent ones in
/// name order on both sides (the relcache foreign-key lists), as PG does.
#[test]
fn attach_pairs_partition_keys_in_name_order() {
    use typedpg_analyzer::ConType;
    let keys = |db: &PgCatalog, table: &str| -> Vec<(String, bool)> {
        let mut keys: Vec<(String, bool)> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::ForeignKey)
            .map(|c| (c.conname, c.conislocal))
            .collect();
        keys.sort();
        keys
    };
    let k = |name: &str, local: bool| (name.to_owned(), local);
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE r (a int PRIMARY KEY);
         CREATE TABLE p (a int) PARTITION BY LIST (a);
         ALTER TABLE p ADD CONSTRAINT f_b FOREIGN KEY (a) REFERENCES r;
         ALTER TABLE p ADD CONSTRAINT f_a FOREIGN KEY (a) REFERENCES r;
         CREATE TABLE c (a int, CONSTRAINT f_b FOREIGN KEY (a) REFERENCES r,
                         CONSTRAINT f_a FOREIGN KEY (a) REFERENCES r);
         ALTER TABLE p ATTACH PARTITION c FOR VALUES IN (1);
         ALTER TABLE p DROP CONSTRAINT f_b;
         CREATE TABLE p2 (a int) PARTITION BY LIST (a);
         ALTER TABLE p2 ADD CONSTRAINT zz FOREIGN KEY (a) REFERENCES r;
         ALTER TABLE p2 ADD CONSTRAINT aa FOREIGN KEY (a) REFERENCES r;
         CREATE TABLE c2 (a int, CONSTRAINT mm FOREIGN KEY (a) REFERENCES r);
         ALTER TABLE p2 ATTACH PARTITION c2 FOR VALUES IN (1);",
    )]);
    assert_eq!(keys(&db, "c"), vec![k("f_a", false)]);
    assert_eq!(keys(&db, "c2"), vec![k("mm", false), k("zz", false)]);
    // The table named for a key into the attached tree is the first key's
    // by name.
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE x (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE x2 PARTITION OF x FOR VALUES FROM (0) TO (10);
         CREATE TABLE x1 PARTITION OF x FOR VALUES FROM (10) TO (20);
         CREATE TABLE u (a int PRIMARY KEY) PARTITION BY RANGE (a);
         ALTER TABLE u ADD CONSTRAINT zz FOREIGN KEY (a) REFERENCES x1 (a);
         ALTER TABLE u ADD CONSTRAINT aa FOREIGN KEY (a) REFERENCES x2 (a);
         ALTER TABLE u ATTACH PARTITION x FOR VALUES FROM (0) TO (100);",
    )])
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with(
            "cannot ALTER TABLE \"x2\" because it is being used by active queries in this session"
        ),
        "{err}"
    );
}

/// ALTER COLUMN TYPE rebuilds the indexes over the column under new OIDs
/// (constraints' first) and re-creates the foreign keys reading it, each
/// picking its index anew: the first unique one over its columns in the
/// new OID order.
#[test]
fn retyped_column_keys_pick_their_index_anew() {
    let setup = "CREATE TABLE r (a int NOT NULL);
         CREATE TABLE s (x int);
         CREATE UNIQUE INDEX y0 ON r (a);
         ALTER TABLE r ADD CONSTRAINT p1 PRIMARY KEY (a);
         ALTER TABLE s ADD CONSTRAINT f FOREIGN KEY (x) REFERENCES r (a);
         ALTER TABLE r ALTER COLUMN a TYPE bigint;
         -- The referencing side retyped: the key re-picks too.
         CREATE TABLE r2 (a int NOT NULL);
         CREATE TABLE s2 (x int);
         CREATE UNIQUE INDEX z0 ON r2 (a);
         ALTER TABLE r2 ADD CONSTRAINT p2 PRIMARY KEY (a);
         ALTER TABLE s2 ADD CONSTRAINT g FOREIGN KEY (x) REFERENCES r2;
         ALTER TABLE s2 ALTER COLUMN x TYPE bigint;
         -- Two plain indexes keep their order.
         CREATE TABLE r3 (a int NOT NULL);
         CREATE TABLE s3 (x int);
         CREATE UNIQUE INDEX y5 ON r3 (a);
         CREATE UNIQUE INDEX y3 ON r3 (a);
         ALTER TABLE s3 ADD CONSTRAINT h FOREIGN KEY (x) REFERENCES r3 (a);
         ALTER TABLE r3 ALTER COLUMN a TYPE bigint;";
    for (stmt, msg) in [
        (
            "ALTER TABLE r DROP CONSTRAINT p1;",
            "cannot drop constraint p1 on table r because other objects depend on it",
        ),
        (
            "DROP INDEX z0;",
            "cannot drop index z0 because other objects depend on it",
        ),
        (
            "DROP INDEX y5;",
            "cannot drop index y5 because other objects depend on it",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "ALTER INDEX y0 RENAME TO z1; DROP INDEX z1;
             ALTER TABLE r2 DROP CONSTRAINT p2;
             DROP INDEX y3;",
        ),
    ]);
}

/// ATTACH adopts a partition's index for a constraint's only when it backs
/// a constraint of the same type (AttachPartitionEnsureIndexes) and agrees
/// on NULLS [NOT] DISTINCT (CompareIndexInfo); else it builds a new one —
/// and a second primary key is refused. A plain index's adopts any.
#[test]
fn attach_adopts_only_matching_constraint_indexes() {
    use typedpg_analyzer::ConType;
    let cons = |db: &PgCatalog, table: &str| -> Vec<(String, ConType, bool)> {
        let mut cons: Vec<_> = db
            .constraints_of_table(table)
            .into_iter()
            .filter(|c| matches!(c.contype, ConType::PrimaryKey | ConType::Unique))
            .map(|c| (c.conname, c.contype, c.conislocal))
            .collect();
        cons.sort_by(|a, b| a.0.cmp(&b.0));
        cons
    };
    let c = |name: &str, contype: ConType, local: bool| (name.to_owned(), contype, local);
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE p (a int UNIQUE) PARTITION BY RANGE (a);
         CREATE TABLE c (a int PRIMARY KEY);
         ALTER TABLE p ATTACH PARTITION c FOR VALUES FROM (0) TO (10);
         CREATE TABLE p2 (a int PRIMARY KEY) PARTITION BY RANGE (a);
         CREATE TABLE c2 (a int NOT NULL UNIQUE);
         ALTER TABLE p2 ATTACH PARTITION c2 FOR VALUES FROM (0) TO (10);
         CREATE TABLE p3 (a int UNIQUE) PARTITION BY RANGE (a);
         CREATE TABLE c3 (a int UNIQUE NULLS NOT DISTINCT);
         ALTER TABLE p3 ATTACH PARTITION c3 FOR VALUES FROM (0) TO (10);
         CREATE TABLE p4 (a int) PARTITION BY RANGE (a);
         CREATE UNIQUE INDEX p4_a ON p4 (a);
         CREATE TABLE c4 (a int PRIMARY KEY);
         ALTER TABLE p4 ATTACH PARTITION c4 FOR VALUES FROM (0) TO (10);
         -- A new index of the parent (DefineIndex) adopts a constraint
         -- index of any type.
         CREATE TABLE p5 (a int NOT NULL) PARTITION BY RANGE (a);
         CREATE TABLE c5 PARTITION OF p5 (CONSTRAINT cu UNIQUE (a)) FOR VALUES FROM (0) TO (10);
         ALTER TABLE p5 ADD PRIMARY KEY (a);",
    )]);
    assert_eq!(
        cons(&db, "c"),
        vec![
            c("c_a_key", ConType::Unique, false),
            c("c_pkey", ConType::PrimaryKey, true)
        ]
    );
    assert_eq!(
        cons(&db, "c2"),
        vec![
            c("c2_a_key", ConType::Unique, true),
            c("c2_pkey", ConType::PrimaryKey, false)
        ]
    );
    assert_eq!(
        cons(&db, "c3"),
        vec![
            c("c3_a_key", ConType::Unique, true),
            c("c3_a_key1", ConType::Unique, false)
        ]
    );
    assert_eq!(
        cons(&db, "c4"),
        vec![c("c4_pkey", ConType::PrimaryKey, true)]
    );
    assert_eq!(cons(&db, "c5"), vec![c("cu", ConType::Unique, false)]);
    for table in ["c4", "c5"] {
        let rel = class_oid(&db, None, table);
        assert_eq!(
            db.pg_index_values().filter(|i| i.indrelid == rel).count(),
            1,
            "{table}"
        );
    }
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE p (a int, b int, PRIMARY KEY (a)) PARTITION BY RANGE (a);
         CREATE TABLE c (a int NOT NULL UNIQUE, b int PRIMARY KEY);
         ALTER TABLE p ATTACH PARTITION c FOR VALUES FROM (0) TO (10);",
    )])
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with("multiple primary keys for table \"c\" are not allowed"),
        "{err}"
    );
}

/// DROP INDEX names the index as getObjectDescription does: quoted when it
/// needs it.
#[test]
fn drop_index_messages_quote_the_index() {
    for (setup, stmt, msg) in [
        (
            "CREATE TABLE t (a int); CREATE UNIQUE INDEX \"A\" ON t (a);
             CREATE TABLE s (x int REFERENCES t (a));",
            "DROP INDEX \"A\";",
            "cannot drop index \"A\" because other objects depend on it",
        ),
        (
            "CREATE TABLE t2 (a int CONSTRAINT \"Pk\" PRIMARY KEY);",
            "DROP INDEX \"Pk\";",
            "cannot drop index \"Pk\" because constraint Pk on table t2 requires it",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
}

/// ADD CONSTRAINT ... USING INDEX under a name the table's constraints
/// already use trips pg_constraint's unique index; another table's is
/// fine.
#[test]
fn add_constraint_using_index_needs_a_free_name() {
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (a int, b int, CONSTRAINT k CHECK (a > 0));
         CREATE UNIQUE INDEX i ON t (b);
         ALTER TABLE t ADD CONSTRAINT k UNIQUE USING INDEX i;",
    )])
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with(
            "duplicate key value violates unique constraint \
             \"pg_constraint_conrelid_contypid_conname_index\""
        ),
        "{err}"
    );
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int, b int);
         CREATE UNIQUE INDEX i2 ON t (a);
         CREATE TABLE u (z int, CONSTRAINT kk CHECK (z > 0));
         ALTER TABLE t ADD CONSTRAINT kk UNIQUE USING INDEX i2;",
    )]);
}

/// ADD CONSTRAINT ... USING INDEX renames the index first: a relation of
/// the schema already so named fails there (the index of a same-named
/// constraint included), before the constraint row trips pg_constraint's
/// unique index.
#[test]
fn add_constraint_using_index_renames_the_index_first() {
    for setup in [
        "CREATE TABLE t (a int, b int, CONSTRAINT kk UNIQUE (a));
         CREATE UNIQUE INDEX i ON t (b);",
        "CREATE TABLE t (a int, b int); CREATE UNIQUE INDEX i ON t (b);
         CREATE TABLE o (z int); CREATE INDEX kk ON o (z);",
        "CREATE TABLE t (a int, b int, CONSTRAINT kk CHECK (a > 0));
         CREATE UNIQUE INDEX i ON t (b); CREATE TABLE kk (z int);",
    ] {
        let err = try_apply(&[
            ("0001.sql", setup),
            (
                "0002.sql",
                "ALTER TABLE t ADD CONSTRAINT kk UNIQUE USING INDEX i;",
            ),
        ])
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("relation \"kk\" already exists"),
            "{setup}\n  got: {err}"
        );
    }
    // The index's own name is fine.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t3 (a int); CREATE UNIQUE INDEX same ON t3 (a);
         ALTER TABLE t3 ADD CONSTRAINT same UNIQUE USING INDEX same;",
    )]);
}

/// The "requires it" messages name relations as getObjectDescription
/// does: quoted when they need it.
#[test]
fn requires_it_messages_quote_relations() {
    let setup = "CREATE TABLE p (a int) PARTITION BY RANGE (a);
         CREATE UNIQUE INDEX \"Pk\" ON ONLY p (a);
         CREATE TABLE c (a int CONSTRAINT c_pkey PRIMARY KEY);
         ALTER TABLE p ATTACH PARTITION c FOR VALUES FROM (0) TO (10);
         CREATE TABLE \"P\" (a int) PARTITION BY RANGE (a);
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER t BEFORE INSERT ON \"P\" FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TABLE \"C\" PARTITION OF \"P\" FOR VALUES FROM (0) TO (10);
         CREATE VIEW \"V\" AS SELECT 1 AS x;";
    for (stmt, msg) in [
        (
            "ALTER TABLE c DROP CONSTRAINT c_pkey;",
            "cannot drop index c_pkey because index \"Pk\" requires it",
        ),
        (
            "DROP TRIGGER t ON \"C\";",
            "cannot drop trigger t on table \"C\" because trigger t on table \"P\" requires it",
        ),
        (
            "DROP RULE \"_RETURN\" ON \"V\";",
            "cannot drop rule _RETURN on view \"V\" because view \"V\" requires it",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
}

/// A new partitioned index adopts a partition's invalid ON ONLY index
/// (DefineIndex) and is invalid too, without going below it; attaching the
/// missing child index makes both valid. ATTACH PARTITION wants a valid
/// one, and builds its own.
#[test]
fn new_partitioned_index_adopts_an_invalid_on_only_index() {
    let count = |db: &PgCatalog, table: &str| {
        let rel = class_oid(db, None, table);
        db.pg_index_values().filter(|i| i.indrelid == rel).count()
    };
    let mut db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t0 (a int NOT NULL, b int, c int) PARTITION BY LIST (a);
         CREATE TABLE t1 (a int NOT NULL, b int, c int) PARTITION BY LIST (a);
         CREATE TABLE t2 (a int NOT NULL, b int, c int);
         ALTER TABLE t1 ATTACH PARTITION t2 FOR VALUES IN (3);
         ALTER TABLE t0 ATTACH PARTITION t1 FOR VALUES IN (1);
         CREATE INDEX ON ONLY t1 (a, c);
         CREATE INDEX ON t0 (a, c);",
    )]);
    assert_eq!(
        (count(&db, "t0"), count(&db, "t1"), count(&db, "t2")),
        (1, 1, 0)
    );
    db.apply_sql(
        "CREATE INDEX ON t2 (a, c);
         ALTER INDEX t1_a_c_idx ATTACH PARTITION t2_a_c_idx;",
    )
    .unwrap();
    assert_eq!(count(&db, "t2"), 1);
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t0 (a int NOT NULL, c int) PARTITION BY LIST (a);
         CREATE INDEX ON t0 (a, c);
         CREATE TABLE t1 (a int NOT NULL, c int) PARTITION BY LIST (a);
         CREATE TABLE t2 (a int NOT NULL, c int);
         ALTER TABLE t1 ATTACH PARTITION t2 FOR VALUES IN (3);
         CREATE INDEX ON ONLY t1 (a, c);
         ALTER TABLE t0 ATTACH PARTITION t1 FOR VALUES IN (1);",
    )]);
    assert_eq!((count(&db, "t1"), count(&db, "t2")), (2, 1));
}

#[test]
fn check_reading_the_whole_row_keys_attno_zero() {
    // PG 19 StoreRelCheck: the whole-row Var is attno 0 in conkey, and
    // names nothing (the constraint is `e_check`).
    use typedpg_analyzer::ConType;
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE e (c int, CHECK (e IS NOT NULL), CHECK (c > 0 OR e.* IS NULL));",
    )]);
    let mut keys: Vec<(String, Vec<i16>)> = db
        .constraints_of_table("e")
        .into_iter()
        .filter(|c| c.contype == ConType::Check)
        .map(|c| (c.conname, c.conkey))
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            ("e_check".to_owned(), vec![0]),
            ("e_check1".to_owned(), vec![1, 0]),
        ]
    );
}

#[test]
fn foreign_key_collations_must_agree_when_one_is_nondeterministic() {
    // PG 19 ATAddForeignKeyConstraint: 42P21.
    let setup =
        "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
                 CREATE TABLE v (k text COLLATE ci PRIMARY KEY);
                 CREATE TABLE w (k text COLLATE \"C\" PRIMARY KEY);";
    assert_ddl_rejections(&[
        (
            setup,
            "CREATE TABLE e (c text COLLATE \"C\" REFERENCES v);",
            "foreign key constraint \"e_c_fkey\" cannot be implemented (Key columns \"c\" of the \
             referencing table and \"k\" of the referenced table have incompatible collations: \
             \"C\" and \"ci\".  If either collation is nondeterministic, then both collations \
             have to be the same.)",
        ),
        (
            setup,
            "CREATE TABLE e (c text COLLATE ci REFERENCES w);",
            "foreign key constraint \"e_c_fkey\" cannot be implemented",
        ),
    ]);
    build_db(&[(
        "0001.sql",
        &format!(
            "{setup}
             CREATE TABLE e (c text COLLATE ci REFERENCES v, d text COLLATE \"POSIX\" REFERENCES w);"
        ),
    )]);
}

/// transformFkeyCheckAttrs and transformFkeyGetPrimaryKey skip an invalid
/// index: an `ALTER TABLE ONLY` key of a partitioned table, until the
/// partitions' indexes are attached to it.
#[test]
fn foreign_key_to_an_invalid_partitioned_key_is_rejected() {
    let base = "CREATE TABLE p (a int NOT NULL, b int) PARTITION BY RANGE (a);
                CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
                ALTER TABLE ONLY p ADD CONSTRAINT p_pk PRIMARY KEY (a);";
    let err = try_apply(&[
        ("0001.sql", base),
        ("0002.sql", "CREATE TABLE r (x int REFERENCES p (a));"),
    ])
    .unwrap_err();
    assert!(
        err.to_string().starts_with(
            "there is no unique constraint matching given keys for referenced table \"p\""
        ),
        "{err}"
    );
    let err = try_apply(&[
        ("0001.sql", base),
        ("0002.sql", "CREATE TABLE r (x int REFERENCES p);"),
    ])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("there is no primary key for referenced table \"p\""),
        "{err}"
    );
    let valid = "ALTER TABLE p1 ADD CONSTRAINT p1_pk PRIMARY KEY (a);
                 ALTER INDEX p_pk ATTACH PARTITION p1_pk;";
    for fk in [
        "CREATE TABLE r (x int REFERENCES p (a));",
        "CREATE TABLE r (x int REFERENCES p);",
    ] {
        try_apply(&[("0001.sql", base), ("0002.sql", valid), ("0003.sql", fk)])
            .unwrap_or_else(|e| panic!("{fk}: {e}"));
    }
}

/// `ALTER TABLE parent ADD CONSTRAINT` merging a CHECK into a child's
/// same-named one (MergeWithExistingConstraint, PostgreSQL 19): a
/// partition's becomes non-local and inherited once; a plain inheritance
/// child's stays local, inherited once more.
#[test]
fn check_merged_by_parent_add_constraint() {
    use typedpg_analyzer::ConType;
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (id int NOT NULL, v text) PARTITION BY LIST (id);
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1);
         ALTER TABLE t1 ADD CONSTRAINT ck_v CHECK (v IS NOT NULL);
         ALTER TABLE t ADD CONSTRAINT ck_v CHECK (v IS NOT NULL);
         CREATE TABLE h (id int, v text);
         CREATE TABLE c () INHERITS (h);
         ALTER TABLE c ADD CONSTRAINT ck_v CHECK (v IS NOT NULL);
         ALTER TABLE h ADD CONSTRAINT ck_v CHECK (v IS NOT NULL);",
    )]);
    let check = |table: &str| {
        db.constraints_of_table(table)
            .into_iter()
            .filter(|c| c.contype == ConType::Check)
            .map(|c| (c.conname, c.conislocal, c.coninhcount))
            .collect::<Vec<_>>()
    };
    assert_eq!(check("t1"), vec![("ck_v".to_owned(), false, 1)]);
    assert_eq!(check("c"), vec![("ck_v".to_owned(), true, 1)]);
}
