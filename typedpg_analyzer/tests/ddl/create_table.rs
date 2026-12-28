//! CREATE TABLE: column types, constraints (NOT NULL, PRIMARY KEY, UNIQUE,
//! CHECK, FOREIGN KEY, GENERATED), defaults, SERIAL / BIGSERIAL / SMALLSERIAL,
//! type modifiers (VARCHAR(n), NUMERIC(p,s)), IF NOT EXISTS semantics.

use crate::common::*;

// ── Basics ──────────────────────────────────────────────────────────────────

#[test]
fn create_table_basic() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE users (
            id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            name TEXT NOT NULL,
            email TEXT NOT NULL,
            age INT
        );",
    )]);

    let table = snap.resolve_table(Some("public"), "users").unwrap();
    assert_eq!(table.relname, "users");
    assert_eq!(table.relkind, RelKind::Table);
    let attrs = snap.attributes_of(table.oid);
    assert_eq!(attrs.len(), 4);

    let id_col = &attrs[0];
    assert_eq!(id_col.attname, "id");
    assert!(id_col.attnotnull);
    assert!(id_col.atthasdef); // IDENTITY

    let name_col = &attrs[1];
    assert_eq!(name_col.attname, "name");
    assert!(name_col.attnotnull);
    assert!(!name_col.atthasdef);

    let age_col = &attrs[3];
    assert_eq!(age_col.attname, "age");
    assert!(!age_col.attnotnull);
    assert!(!age_col.atthasdef);
}

#[test]
fn create_table_with_default() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (
            id SERIAL PRIMARY KEY,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
            name TEXT NOT NULL
        );",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let id_col = &attrs[0];
    assert!(id_col.atthasdef); // SERIAL

    let created_col = &attrs[1];
    assert!(created_col.atthasdef); // DEFAULT now()
    assert!(created_col.attnotnull);

    let name_col = &attrs[2];
    assert!(!name_col.atthasdef);
}

/// AddRelationNewConstraints stores no default that cooks to a bare null
/// constant: `pg_attribute.atthasdef` stays false, in CREATE TABLE, ADD
/// COLUMN and ALTER COLUMN SET DEFAULT alike. A domain column's cooks to a
/// CoerceToDomain, and a typmod's length coercion or a cast to another type
/// is no constant either: those are kept.
#[test]
fn null_constant_default_is_no_default() {
    let snap = build(&[(
        "0001.sql",
        "CREATE DOMAIN dm AS int DEFAULT 5;
         CREATE TABLE t (
            a int NOT NULL DEFAULT NULL,
            b int DEFAULT NULL::int,
            c text DEFAULT CAST(NULL AS text),
            d dm DEFAULT NULL,
            e varchar(5) DEFAULT NULL,
            f int DEFAULT NULL::int8,
            g int NOT NULL DEFAULT 1,
            h int DEFAULT 2
         );
         ALTER TABLE t ALTER g SET DEFAULT NULL;
         ALTER TABLE t ADD COLUMN i int DEFAULT NULL;
         ALTER TABLE t ALTER h SET DEFAULT NULL::int8;
         CREATE TABLE p (a int NOT NULL DEFAULT 7);
         CREATE TABLE c (a int DEFAULT NULL) INHERITS (p);",
    )]);
    let has_default = |rel: &str, col: &str| {
        let table = snap.resolve_table(None, rel).unwrap();
        snap.attributes_of(table.oid)
            .iter()
            .find(|a| a.attname == col)
            .unwrap()
            .atthasdef
    };
    for (rel, col, expected) in [
        ("t", "a", false),
        ("t", "b", false),
        ("t", "c", false),
        ("t", "d", true),
        ("t", "e", true),
        ("t", "f", true),
        ("t", "g", false),
        ("t", "h", true),
        ("t", "i", false),
        ("p", "a", true),
        // The child's own DEFAULT NULL overrides the parent's default.
        ("c", "a", false),
    ] {
        assert_eq!(has_default(rel, col), expected, "{rel}.{col}");
    }
    // ATExecAddIdentity refuses a column with a default only.
    build(&[(
        "0001.sql",
        "CREATE TABLE idt (a int NOT NULL DEFAULT NULL);
         ALTER TABLE idt ALTER a ADD GENERATED ALWAYS AS IDENTITY;
         CREATE TABLE idt2 (a int NOT NULL DEFAULT 1);
         ALTER TABLE idt2 ALTER a SET DEFAULT NULL;
         ALTER TABLE idt2 ALTER a ADD GENERATED ALWAYS AS IDENTITY;",
    )]);
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE idt3 (a int NOT NULL DEFAULT NULL::int8);
         ALTER TABLE idt3 ALTER a ADD GENERATED ALWAYS AS IDENTITY;",
    )])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("column \"a\" of relation \"idt3\" already has a default value"),
        "{err}"
    );
}

#[test]
fn create_table_registers_composite_and_array_types() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE items (id INT NOT NULL, name TEXT);",
    )]);

    // Composite type for the table.
    let ct = snap.resolve_type_by_name(Some("public"), "items").unwrap();
    assert_eq!(ct.typtype, TypType::Composite);

    // Array type.
    let at = snap.resolve_type_by_name(Some("public"), "_items").unwrap();
    assert_eq!(at.typcategory, TypCategory::Array);
}

#[test]
fn create_table_if_not_exists() {
    let snap = build(&[
        ("0001.sql", "CREATE TABLE t (id INT NOT NULL);"),
        (
            "0002.sql",
            "CREATE TABLE IF NOT EXISTS t (id INT, name TEXT);",
        ),
    ]);

    let table = snap.resolve_table(None, "t").unwrap();
    // Should still have original schema (1 column), not the second one.
    assert_eq!(snap.attributes_of(table.oid).len(), 1);
}

// ── Schema-qualified tables ─────────────────────────────────────────────────

#[test]
fn create_schema_with_table() {
    let snap = build(&[(
        "0001.sql",
        "CREATE SCHEMA myapp;
         CREATE TABLE myapp.items (id INT NOT NULL, name TEXT NOT NULL);",
    )]);

    let table = snap.resolve_table(Some("myapp"), "items").unwrap();
    assert_eq!(snap.attributes_of(table.oid).len(), 2);
    assert_eq!(snap.namespace_name(table.relnamespace), Some("myapp"));
}

#[test]
fn on_commit_requires_a_temporary_table() {
    // DefineRelation (PG 18, 42P16): any ON COMMIT, PRESERVE ROWS included,
    // needs TEMP. CREATE TABLE AS tests it before the namespace lookup that
    // makes `pg_temp.name` temporary; CREATE TABLE after it.
    for sql in [
        "CREATE TABLE tt2 (col) ON COMMIT DELETE ROWS AS SELECT 1;",
        "CREATE TABLE tt3 (col) ON COMMIT PRESERVE ROWS AS SELECT 1;",
        "CREATE TABLE pg_temp.tt4 (col) ON COMMIT DROP AS SELECT 1;",
        "CREATE TABLE tt5 (col int) ON COMMIT DELETE ROWS;",
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(
            err.to_string()
                .starts_with("ON COMMIT can only be used on temporary tables"),
            "{sql}\n  got: {err}"
        );
    }
    build_db(&[(
        "0001.sql",
        "CREATE TEMP TABLE tt6 (col) ON COMMIT DELETE ROWS AS SELECT 1;
         CREATE TEMP TABLE tt7 ON COMMIT PRESERVE ROWS AS SELECT 1 AS x WITH NO DATA;
         CREATE TABLE pg_temp.tt8 (col int) ON COMMIT DELETE ROWS;",
    )]);
}

#[test]
fn pg_temp_only_takes_temporary_relations() {
    // RangeVarAdjustRelationPersistence (PG 18, 42P16): an UNLOGGED relation
    // can't go in the temporary schema; a permanent one becomes temporary.
    for sql in [
        "CREATE UNLOGGED TABLE pg_temp.unlogged3 (a int primary key);",
        "CREATE UNLOGGED TABLE pg_temp.u4 AS SELECT 1;",
        "CREATE UNLOGGED SEQUENCE pg_temp.s1;",
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(
            err.to_string()
                .starts_with("only temporary relations may be created in temporary schemas"),
            "{sql}\n  got: {err}"
        );
    }
    build_db(&[(
        "0001.sql",
        "CREATE TABLE pg_temp.u5 (a int); CREATE UNLOGGED TABLE u6 (a int);",
    )]);
}

// ── No-op DDL shouldn't fail ────────────────────────────────────────────────

#[test]
fn noops_dont_fail() {
    let _snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL);
         CREATE INDEX idx_t ON t (id);
         CREATE SEQUENCE my_seq;
         GRANT SELECT ON t TO PUBLIC;
         COMMENT ON TABLE t IS 'test table';",
    )]);
}

// ── Duplicates ──────────────────────────────────────────────────────────────

#[test]
fn create_table_duplicate_without_if_not_exists_errors() {
    let result = try_apply(&[
        ("0001.sql", "CREATE TABLE t (id INT NOT NULL);"),
        ("0002.sql", "CREATE TABLE t (name TEXT NOT NULL);"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DuplicateObject(_),
        "relation \"t\" already exists"
    );
}

#[test]
fn create_table_duplicate_column_names_errors() {
    let result = try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL, name TEXT, id TEXT);",
    )]);

    assert_ddl_err!(
        result,
        DdlError::DuplicateObject(_),
        "column \"id\" specified more than once",
    );
}

#[test]
fn create_table_if_not_exists_different_schema_creates_both() {
    // IF NOT EXISTS on a qualified name only skips when an object exists with
    // the SAME schema+name. Different schemas ⇒ two independent tables.
    let snap = build(&[(
        "0001.sql",
        "CREATE SCHEMA other;
         CREATE TABLE public.t (id INT NOT NULL);
         CREATE TABLE IF NOT EXISTS other.t (id INT NOT NULL, name TEXT NOT NULL);",
    )]);

    let t1 = snap.resolve_table(Some("public"), "t").unwrap();
    assert_eq!(snap.attributes_of(t1.oid).len(), 1);

    let t2 = snap.resolve_table(Some("other"), "t").unwrap();
    assert_eq!(snap.attributes_of(t2.oid).len(), 2);
}

// ── SERIAL / BIGSERIAL / SMALLSERIAL ────────────────────────────────────────

#[test]
fn serial_without_pk_is_not_null() {
    let snap = build(&[("0001.sql", "CREATE TABLE t (id SERIAL, name TEXT);")]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let id_col = attrs.iter().find(|c| c.attname == "id").unwrap();
    // PG 18 (transformColumnDefinition): serial implies NOT NULL even
    // without a PRIMARY KEY — `attnotnull = t`.
    assert!(id_col.attnotnull, "SERIAL is NOT NULL");
    assert!(id_col.atthasdef, "SERIAL should have a default");
}

#[test]
fn bigserial_resolves_to_int8() {
    let snap = build(&[("0001.sql", "CREATE TABLE t (id BIGSERIAL PRIMARY KEY);")]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let id_col = attrs.iter().find(|c| c.attname == "id").unwrap();
    let int8_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "int8")
        .unwrap()
        .oid;
    assert_eq!(
        id_col.atttypid, int8_oid,
        "BIGSERIAL should resolve to int8"
    );
    assert!(id_col.atthasdef, "BIGSERIAL should have a default");
    assert!(
        id_col.attnotnull,
        "BIGSERIAL PRIMARY KEY should be NOT NULL"
    );
}

#[test]
fn smallserial_resolves_to_int2() {
    let snap = build(&[("0001.sql", "CREATE TABLE t (id SMALLSERIAL NOT NULL);")]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let id_col = attrs.iter().find(|c| c.attname == "id").unwrap();
    let int2_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "int2")
        .unwrap()
        .oid;
    assert_eq!(
        id_col.atttypid, int2_oid,
        "SMALLSERIAL should resolve to int2"
    );
}

// ── Type modifiers (VARCHAR(n), NUMERIC(p,s)) and common column types ──────

#[test]
fn varchar_and_char_resolve_to_varchar_and_bpchar() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (name VARCHAR(100) NOT NULL, code CHAR(5) NOT NULL);",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let name = attrs.iter().find(|c| c.attname == "name").unwrap();
    let code = attrs.iter().find(|c| c.attname == "code").unwrap();

    assert_ne!(name.atttypid.get(), 0, "VARCHAR(100) should resolve");
    assert_ne!(code.atttypid.get(), 0, "CHAR(5) should resolve");

    let varchar_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "varchar")
        .unwrap()
        .oid;
    assert_eq!(name.atttypid, varchar_oid);
}

#[test]
fn numeric_and_decimal_resolve_to_numeric() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (amount NUMERIC(10,2) NOT NULL, factor DECIMAL NOT NULL);",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let amount = attrs.iter().find(|c| c.attname == "amount").unwrap();
    let factor = attrs.iter().find(|c| c.attname == "factor").unwrap();

    let numeric_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "numeric")
        .unwrap()
        .oid;
    assert_eq!(amount.atttypid, numeric_oid);
    assert_eq!(
        factor.atttypid, numeric_oid,
        "DECIMAL should resolve to numeric"
    );
}

#[test]
fn datetime_types_resolve() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (
            a TIMESTAMP NOT NULL,
            b TIMESTAMPTZ NOT NULL,
            c DATE NOT NULL,
            d TIME NOT NULL,
            e INTERVAL NOT NULL
        );",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    for col in attrs {
        assert_ne!(
            col.atttypid.get(),
            0,
            "column '{}' must resolve",
            col.attname
        );
    }
}

#[test]
fn json_and_jsonb_types_resolve() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (data JSONB NOT NULL, meta JSON);",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let data = attrs.iter().find(|c| c.attname == "data").unwrap();
    let meta = attrs.iter().find(|c| c.attname == "meta").unwrap();

    let jsonb_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "jsonb")
        .unwrap()
        .oid;
    let json_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "json")
        .unwrap()
        .oid;
    assert_eq!(data.atttypid, jsonb_oid);
    assert_eq!(meta.atttypid, json_oid);
    assert!(!meta.attnotnull, "JSON without NOT NULL should be nullable");
}

#[test]
fn uuid_type_with_default() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id UUID NOT NULL DEFAULT gen_random_uuid(), name TEXT NOT NULL);",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let id = attrs.iter().find(|c| c.attname == "id").unwrap();
    let uuid_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "uuid")
        .unwrap()
        .oid;
    assert_eq!(id.atttypid, uuid_oid);
    assert!(
        id.atthasdef,
        "DEFAULT gen_random_uuid() must set has_default"
    );
}

// ── Column-level constraints (parse + NOT NULL propagation) ────────────────

#[test]
fn unique_constraint_does_not_imply_not_null() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (
            id SERIAL PRIMARY KEY,
            email TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL
        );",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    assert_eq!(attrs.len(), 3);
    let email = attrs.iter().find(|c| c.attname == "email").unwrap();
    assert!(email.attnotnull);
}

#[test]
fn foreign_key_constraint_parses_without_affecting_column() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE posts (
             id SERIAL PRIMARY KEY,
             user_id INT NOT NULL REFERENCES users(id),
             title TEXT NOT NULL
         );",
    )]);

    let posts = snap.resolve_table(None, "posts").unwrap();
    let attrs = snap.attributes_of(posts.oid);
    assert_eq!(attrs.len(), 3);
    let user_id = attrs.iter().find(|c| c.attname == "user_id").unwrap();
    assert!(user_id.attnotnull);
}

#[test]
fn check_constraint_parses() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (
            id INT NOT NULL,
            age INT CHECK (age >= 0 AND age <= 200),
            status TEXT NOT NULL CHECK (status IN ('active', 'inactive'))
        );",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    assert_eq!(snap.attributes_of(table.oid).len(), 3);
}

#[test]
fn generated_stored_column_has_default() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (a INT NOT NULL, b INT GENERATED ALWAYS AS (a * 2) STORED);",
    )]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    let b = attrs.iter().find(|c| c.attname == "b").unwrap();
    assert!(
        b.atthasdef,
        "GENERATED ALWAYS AS (stored) must set has_default"
    );
}

// ── VOLATILE function rejection (CHECK / GENERATED / index expressions) ────
//
// PG forbids VOLATILE functions (random(), gen_random_uuid(), nextval(), …)
// from CHECK constraints, `GENERATED … STORED` expressions, and index
// expressions — otherwise the constraint/index/generated value could
// disagree with itself between rows or scans.
//
// We don't model `pg_proc.provolatile` (every pg_catalog function would
// need an extra column) so the volatility check is name-based against a
// hard-coded allow-list of well-known VOLATILE functions.

#[test]
fn volatile_function_in_check_constraint_is_accepted_at_ddl_time() {
    // Despite documentation suggesting CHECK constraints should be
    // IMMUTABLE, PG does not enforce this at DDL time — the constraint is
    // accepted and only flagged at runtime if PG actually trips on the
    // mutability. The analyzer mirrors this so it doesn't reject DDL that
    // PG happily accepts.
    try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL CHECK (id < (random() * 100)::int));",
    )])
    .expect("PG accepts volatile-in-CHECK at DDL time, so the analyzer must too");
}

#[test]
fn volatile_function_in_generated_stored_column_should_error() {
    // PG: `generation expression is not immutable`. The expression must be
    // pure of the row's own columns.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (
                id INT NOT NULL,
                noise NUMERIC GENERATED ALWAYS AS (random() * id) STORED
            );",
        )]),
        DdlError::UnsupportedDdl(_),
        "generation expression is not immutable: function \"random\" must be marked IMMUTABLE",
    );
}

#[test]
fn volatile_function_in_table_level_check_constraint_is_accepted() {
    // Table-level CHECK behaves identically to column-level: PG accepts
    // volatile expressions at DDL time; the analyzer mirrors that.
    try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (
            id INT NOT NULL,
            CHECK (id < (random() * 100)::int)
        );",
    )])
    .expect("PG accepts volatile-in-CHECK at DDL time");
}

#[test]
fn alter_table_add_volatile_check_constraint_is_accepted() {
    try_apply(&[
        ("0001.sql", "CREATE TABLE t (id INT NOT NULL);"),
        (
            "0002.sql",
            "ALTER TABLE t ADD CONSTRAINT chk CHECK (id > random()::int);",
        ),
    ])
    .expect("PG accepts volatile-in-CHECK at DDL time");
}

#[test]
fn check_constraint_calling_immutable_function_is_accepted() {
    // The volatility check must not reject everyday IMMUTABLE functions —
    // length, abs, lower, etc. show up routinely in CHECK constraints.
    try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (
            id INT NOT NULL,
            name TEXT NOT NULL CHECK (length(name) > 0)
         );",
    )])
    .expect("length() is IMMUTABLE — must be accepted");
}

#[test]
fn nested_volatile_call_in_check_is_accepted() {
    // PG doesn't run the volatility walk on CHECK at DDL time, so even a
    // VOLATILE call buried inside COALESCE / NULLIF / arithmetic / casts
    // sails through. The analyzer matches that behavior.
    try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (
            id INT NOT NULL CHECK (id > COALESCE(NULLIF((random() * 10)::int, 0), 1))
        );",
    )])
    .expect("PG accepts volatile-in-CHECK at DDL time");
}

#[test]
fn nextval_in_check_constraint_is_accepted_at_ddl_time() {
    // `nextval` is VOLATILE, but PG still accepts it inside a CHECK at DDL
    // time — only runtime evaluation may flag it.
    try_apply(&[
        ("0001.sql", "CREATE SEQUENCE seq;"),
        (
            "0002.sql",
            "CREATE TABLE t (id INT NOT NULL CHECK (id < nextval('seq')::int));",
        ),
    ])
    .expect("PG accepts volatile-in-CHECK at DDL time");
}

#[test]
fn gen_random_uuid_in_generated_column_is_rejected() {
    // `gen_random_uuid` is VOLATILE — generated columns must be pure.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (
                id INT NOT NULL,
                token UUID GENERATED ALWAYS AS (gen_random_uuid()) STORED
            );",
        )]),
        DdlError::UnsupportedDdl(_),
        "generation expression is not immutable: function \"gen_random_uuid\" must be marked IMMUTABLE",
    );
}

// ── CHECK constraint must produce boolean (PG: argument of CHECK must be
// type boolean, not type X). We type-check the parsed expression against
// the freshly-built table's columns and reject anything that isn't bool.

#[test]
fn check_constraint_returning_int_is_rejected() {
    // `CHECK (id)` — `id` is int, not boolean.
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t (id INT NOT NULL CHECK (id));",)]),
        DdlError::UnsupportedDdl(_),
        "argument of CHECK must be type boolean, not type integer (CHECK constraint on t.id)",
    );
}

#[test]
fn check_constraint_returning_text_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL CHECK (name));",
        )]),
        DdlError::UnsupportedDdl(_),
        "argument of CHECK must be type boolean, not type text (CHECK constraint on t.name)",
    );
}

#[test]
fn table_level_check_returning_int_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (
                id  INT NOT NULL,
                qty INT NOT NULL,
                CHECK (id + qty)
            );",
        )]),
        DdlError::UnsupportedDdl(_),
        "argument of CHECK must be type boolean, not type integer (table-level CHECK constraint on \"t\")",
    );
}

#[test]
fn check_constraint_returning_bool_expression_is_accepted() {
    // Sanity: the type check must not reject legitimate boolean CHECKs.
    try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (
            id    INT  NOT NULL CHECK (id > 0),
            label TEXT NOT NULL CHECK (length(label) > 0),
            qty   INT  NOT NULL,
            CHECK (id < qty)
         );",
    )])
    .expect("boolean CHECK expressions must be accepted");
}

// coerce_to_boolean coerces a condition to boolean on assignment: a domain
// over boolean is accepted wherever a boolean is (CHECK, a partial index's
// WHERE, a policy, a trigger's WHEN, a rule's WHERE, a publication's
// WHERE), and so is a type with an assignment cast to boolean.

#[test]
fn check_constraint_over_a_boolean_domain_is_accepted() {
    try_apply(&[
        (
            "0001.sql",
            "CREATE DOMAIN dbool AS boolean;
             CREATE TABLE t (
                 id INT PRIMARY KEY,
                 b  dbool CHECK (b),
                 c  dbool,
                 CHECK (c)
             );
             ALTER TABLE t ADD CONSTRAINT t_b_or_c CHECK ((b OR c)::dbool);
             CREATE DOMAIN positive AS int CHECK ((VALUE > 0)::dbool);",
        ),
        // ALTER COLUMN TYPE checks the CHECKs and partial indexes reading
        // the column again.
        (
            "0002.sql",
            "CREATE TABLE u (id INT PRIMARY KEY, b boolean CHECK (b));
             CREATE INDEX u_b ON u (id) WHERE b;
             ALTER TABLE u ALTER COLUMN b TYPE dbool;",
        ),
    ])
    .expect("a domain over boolean is a CHECK's boolean");
}

#[test]
fn conditions_over_a_boolean_domain_are_accepted() {
    try_apply(&[(
        "0001.sql",
        "CREATE DOMAIN dbool AS boolean;
         CREATE TABLE t (id INT PRIMARY KEY, b dbool NOT NULL);
         CREATE INDEX t_b ON t (id) WHERE b;
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         CREATE POLICY t_p ON t USING (b) WITH CHECK (b);
         CREATE FUNCTION t_trg() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER t_tr BEFORE UPDATE ON t
             FOR EACH ROW WHEN (NEW.b) EXECUTE FUNCTION t_trg();
         CREATE TABLE t_log (id INT);
         CREATE RULE t_r AS ON UPDATE TO t WHERE NEW.b DO ALSO INSERT INTO t_log VALUES (NEW.id);",
    )])
    .expect("a domain over boolean is a condition's boolean");
    // A publication's WHERE coerces it too, then refuses the user-defined
    // type.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE DOMAIN dbool AS boolean;
             CREATE TABLE t (id INT PRIMARY KEY, b dbool NOT NULL);
             CREATE PUBLICATION t_pub FOR TABLE t WHERE (b) WITH (publish = 'insert');",
        )]),
        DdlError::UnsupportedDdl(_),
        "invalid publication WHERE expression (User-defined types are not allowed.)",
    );
}

#[test]
fn check_constraint_with_an_assignment_cast_to_boolean_is_accepted() {
    try_apply(&[(
        "0001.sql",
        "CREATE TYPE flag AS ENUM ('no', 'yes');
         CREATE FUNCTION flag_bool(flag) RETURNS boolean LANGUAGE sql IMMUTABLE
             AS $$ SELECT $1 = 'yes' $$;
         CREATE CAST (flag AS boolean) WITH FUNCTION flag_bool(flag) AS ASSIGNMENT;
         CREATE TABLE t (id INT PRIMARY KEY, f flag CHECK (f));",
    )])
    .expect("an assignment cast to boolean is a CHECK's boolean");
}

#[test]
fn check_constraint_over_a_domain_over_int_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE DOMAIN dint AS int;
             CREATE TABLE t (id INT PRIMARY KEY, n dint CHECK (n));",
        )]),
        DdlError::UnsupportedDdl(_),
        "argument of CHECK must be type boolean, not type dint (CHECK constraint on t.n)",
    );
}

#[test]
fn alter_table_add_check_returning_int_is_rejected() {
    assert_ddl_err!(
        try_apply(&[
            ("0001.sql", "CREATE TABLE t (id INT NOT NULL);"),
            ("0002.sql", "ALTER TABLE t ADD CONSTRAINT chk CHECK (id);"),
        ]),
        DdlError::UnsupportedDdl(_),
        "argument of CHECK must be type boolean, not type integer (CHECK constraint on \"t\")",
    );
}

#[test]
fn check_constraint_referencing_unknown_column_is_rejected() {
    // PG: `column "ghost" does not exist`. The CHECK type-checker walks
    // the expression in the table's scope, so unknown column references
    // are caught here too.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL CHECK (ghost > 0));",
        )]),
        DdlError::UnsupportedDdl(_),
        "column \"ghost\" does not exist (in CHECK constraint on t.id)",
    );
}

// ── GENERATED expression must be assignable to the column's declared type ──

#[test]
fn generated_column_with_mismatched_type_is_rejected() {
    // The expression returns text (`upper`), but the column is declared
    // INT — assignment goal fails the check.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (
                id    INT  NOT NULL,
                label TEXT NOT NULL,
                bad   INT  GENERATED ALWAYS AS (upper(label)) STORED
            );",
        )]),
        DdlError::UnsupportedDdl(_),
        "column \"bad\" is of type integer but default expression is of type text (You will need \
         to rewrite or cast the expression.)",
    );
}

#[test]
fn generated_column_with_compatible_type_is_accepted() {
    // `upper(label)` returns text — fits a text column. Sanity for the
    // type check: it must not over-reject.
    try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (
            id    INT  NOT NULL,
            label TEXT NOT NULL,
            upper_label TEXT GENERATED ALWAYS AS (upper(label)) STORED
         );",
    )])
    .expect("type-matching GENERATED must be accepted");
}

#[test]
fn generated_column_with_assignable_numeric_widening_is_accepted() {
    // PG widens int → bigint via assignment cast — the analyzer mirrors that.
    try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (
            id INT NOT NULL,
            big_id BIGINT GENERATED ALWAYS AS (id) STORED
         );",
    )])
    .expect("int → bigint assignment must be accepted in a generated column");
}

#[test]
fn generated_column_referencing_unknown_column_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (
                id INT NOT NULL,
                bad INT GENERATED ALWAYS AS (ghost + 1) STORED
            );",
        )]),
        DdlError::UnsupportedDdl(_),
        "column \"ghost\" does not exist (in GENERATED expression on t.bad)",
    );
}

// ── Param inference after DDL (GROUP BY / HAVING context) ───────────────────

#[test]
fn param_in_group_by_and_having_is_inferred() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE orders (id BIGINT, total INT NOT NULL);",
    )]);

    let info = db
        .analyze(
            "SELECT total, COUNT(*) AS c
             FROM orders
             GROUP BY total
             HAVING COUNT(*) > $min",
        )
        .expect("HAVING param should be resolvable");
    assert_eq!(info.params.len(), 1);
    assert_eq!(
        info.params[0].pg_type,
        Type::Basic {
            schema: "pg_catalog".into(),
            name: "int8".into(),
            extension: None,
            typmod: None,
            collation: None,
        }
    );
}

// ── Type name resolution (PG `typenameTypeId`) ──────────────────────────────

#[test]
fn unknown_column_type_is_rejected() {
    // PG 18: ERROR 42704 type "nosuchtype" does not exist.
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t (a nosuchtype);")]),
        DdlError::TypeNotFound(_),
        "type \"nosuchtype\" does not exist",
    );
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t (a nosuch[]);")]),
        DdlError::TypeNotFound(_),
        "type \"nosuch[]\" does not exist",
    );
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t (a public.nosuch);")]),
        DdlError::TypeNotFound(_),
        "type \"public.nosuch\" does not exist",
    );
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t (a nosch.typ);")]),
        DdlError::TypeNotFound(_),
        "schema \"nosch\" does not exist (typedpg knows only a fresh PostgreSQL's objects and what the migrations create; declare an object created outside them in the database's `extra_migrations`)",
    );
    // A quoted keyword spelling is a plain identifier, not the int4 alias.
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t (a \"integer\");")]),
        DdlError::TypeNotFound(_),
        "type \"integer\" does not exist",
    );
}

#[test]
fn type_outside_search_path_is_not_visible() {
    // PG 18: the enum lives in `s`, which is not on the search path.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE SCHEMA s; CREATE TYPE s.mood AS ENUM ('a'); CREATE TABLE t2 (m mood);",
        )]),
        DdlError::TypeNotFound(_),
        "type \"mood\" does not exist",
    );
}

#[test]
fn alter_table_with_unknown_type_is_rejected() {
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t3 (a int); ALTER TABLE t3 ADD COLUMN b nosuchtype;",
        )]),
        DdlError::TypeNotFound(_),
        "type \"nosuchtype\" does not exist",
    );
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t3 (a int); ALTER TABLE t3 ALTER COLUMN a TYPE nosuchtype;",
        )]),
        DdlError::TypeNotFound(_),
        "type \"nosuchtype\" does not exist",
    );
}

#[test]
fn quoted_char_is_the_internal_single_byte_type() {
    // PG 18 `\d t`: a "char", b character(1), c bpchar.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a \"char\", b char, c \"bpchar\");",
    )]);
    let info = db.analyze("SELECT a, b, c FROM t").unwrap();
    assert_cols(
        &info,
        vec![
            cn("a", basic("pg_catalog", "char")),
            cn("b", basic_with_typmod("pg_catalog", "bpchar", 5)),
            cn("c", bpchar()),
        ],
    );
}

// ── CREATE TABLE ... OF type / LIKE ─────────────────────────────────────────

#[test]
fn typed_table_gets_the_type_columns() {
    // PG 18 `\d people`: name text not null, age integer.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TYPE person AS (name text, age int);
         CREATE TABLE people OF person (name NOT NULL);
         CREATE TABLE people4 OF person (name WITH OPTIONS DEFAULT 'x', age PRIMARY KEY);",
    )]);
    assert_cols(
        &db.analyze("SELECT * FROM people").unwrap(),
        vec![c("name", text()), cn("age", int4())],
    );
    assert_cols(
        &db.analyze("SELECT * FROM people4").unwrap(),
        vec![cn("name", text()), c("age", int4())],
    );
}

#[test]
fn typed_table_errors() {
    // PG 18: 42703 column "extra" does not exist; 42809 type integer is not
    // a composite type.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TYPE person AS (name text, age int);
             CREATE TABLE people2 OF person (extra NOT NULL);",
        )]),
        DdlError::Parse(_),
        "column \"extra\" does not exist",
    );
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE people3 OF int4;")]),
        DdlError::Parse(_),
        "type integer is not a composite type",
    );
}

#[test]
fn like_copies_the_source_columns() {
    // PG 18: u has a integer not null, b integer — with or without INCLUDING.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int NOT NULL, b int);
         CREATE TABLE u (LIKE t INCLUDING ALL);
         CREATE TABLE u2 (LIKE t);
         CREATE TABLE u3 (x int, LIKE t, y text);",
    )]);
    let expected = vec![c("a", int4()), cn("b", int4())];
    assert_cols(&db.analyze("SELECT * FROM u").unwrap(), expected.clone());
    assert_cols(&db.analyze("SELECT a, b FROM u2").unwrap(), expected);
    assert_cols(
        &db.analyze("SELECT * FROM u3").unwrap(),
        vec![
            cn("x", int4()),
            c("a", int4()),
            cn("b", int4()),
            cn("y", text()),
        ],
    );
}

#[test]
fn like_copies_defaults_generated_and_identity_only_when_included() {
    // PG 18: plain LIKE drops the default, generation expression and
    // identity (a NOT NULL stays), so `b` becomes an ordinary column and
    // `i` must be supplied. INCLUDING ALL keeps them.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE p (a int NOT NULL DEFAULT 1,
                         b text GENERATED ALWAYS AS ('x') STORED,
                         i int GENERATED ALWAYS AS IDENTITY);
         CREATE TABLE lk (LIKE p);
         CREATE TABLE lk2 (LIKE p INCLUDING ALL);",
    )]);
    let lk = class_oid(&db, Some("public"), "lk");
    let attrs = db.attributes_of(lk);
    assert!(attrs.iter().all(|a| !a.atthasdef), "{attrs:?}");
    assert!(attrs.iter().all(|a| a.attgenerated.is_none()));
    assert!(attrs.iter().all(|a| a.attidentity.is_none()));
    assert!(attrs.iter().find(|a| a.attname == "i").unwrap().attnotnull);
    let lk2 = class_oid(&db, Some("public"), "lk2");
    let attrs = db.attributes_of(lk2);
    assert!(attrs.iter().find(|a| a.attname == "a").unwrap().atthasdef);
    assert!(
        attrs
            .iter()
            .find(|a| a.attname == "b")
            .unwrap()
            .attgenerated
            .is_some()
    );
    assert!(
        attrs
            .iter()
            .find(|a| a.attname == "i")
            .unwrap()
            .attidentity
            .is_some()
    );
    // The generated column is writable in the plain copy.
    db.analyze("INSERT INTO lk (a, b, i) VALUES (1, 'y', 2)")
        .unwrap();
}

#[test]
fn like_including_indexes_copies_the_keys() {
    // PG 18 `\d w`: "w_pkey" PRIMARY KEY (a), "w_b_key" UNIQUE CONSTRAINT (b).
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE u (a int PRIMARY KEY, b int UNIQUE, c int CHECK (c > 0));
         CREATE TABLE w (LIKE u INCLUDING ALL);",
    )]);
    db.analyze(
        "INSERT INTO w (a, b, c) VALUES (1, 2, 3) ON CONFLICT ON CONSTRAINT w_pkey DO NOTHING",
    )
    .unwrap();
    db.analyze("INSERT INTO w (a, b, c) VALUES (1, 2, 3) ON CONFLICT (b) DO NOTHING")
        .unwrap();
}

#[test]
fn like_including_indexes_copies_exclusion_constraints() {
    // generateClonedIndexStmt: the copy is an exclusion constraint again,
    // named `<table>_<columns>_excl`, with the source's access method.
    let setup = "CREATE TABLE s (r int4range, EXCLUDE USING gist (r WITH &&));
                 CREATE TABLE t (LIKE s INCLUDING INDEXES);";
    let db = build_db(&[("0001.sql", setup)]);
    assert!(
        db.constraints_of_table("t")
            .iter()
            .any(|c| c.conname == "t_r_excl" && c.contype == typedpg_analyzer::ConType::Exclusion)
    );
    let err = try_apply(&[
        ("0001.sql", setup),
        ("0002.sql", "CREATE INDEX t_r_excl ON t (r);"),
    ])
    .unwrap_err();
    assert_eq!(err.to_string(), "relation \"t_r_excl\" already exists");
    // The copied index keeps its access method (GiST clusters).
    build_db(&[
        ("0001.sql", setup),
        ("0002.sql", "ALTER TABLE t CLUSTER ON t_r_excl;"),
    ]);
}

#[test]
fn like_errors() {
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE lk7 (LIKE nosuch);")]),
        DdlError::TableNotFound(_),
        "relation \"nosuch\" does not exist",
    );
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE SEQUENCE sq; CREATE TABLE lk6 (LIKE sq);",
        )]),
        DdlError::Parse(_),
        "relation \"sq\" is invalid in LIKE clause",
    );
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE p (a int); CREATE TABLE lk3 (a int, LIKE p);",
        )]),
        DdlError::DuplicateObject(_),
        "column \"a\" specified more than once",
    );
}

#[test]
fn primary_key_on_missing_column_is_rejected() {
    // PG 18: 42703 column "b" named in key does not exist.
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t (a int, PRIMARY KEY (b));")]),
        DdlError::Parse(_),
        "column \"b\" named in key does not exist",
    );
}

// ── DEFAULT expressions (cookDefault) ───────────────────────────────────────

#[test]
fn default_expressions_are_type_checked() {
    // PG 18 wording for each rejected DEFAULT.
    for (sql, msg) in [
        (
            "CREATE TABLE t (a int DEFAULT now());",
            "column \"a\" is of type integer but default expression is of type timestamp with time zone",
        ),
        (
            "CREATE TABLE t (a int DEFAULT 'abc');",
            "invalid input syntax for type integer: \"abc\"",
        ),
        (
            "CREATE TABLE t (a int, b int DEFAULT a);",
            "cannot use column reference in DEFAULT expression",
        ),
        (
            "CREATE TABLE t (a int DEFAULT (SELECT 1));",
            "cannot use subquery in DEFAULT expression",
        ),
        (
            "CREATE TABLE t2 (a int DEFAULT count(*));",
            "aggregate functions are not allowed in DEFAULT expressions",
        ),
        (
            "CREATE TABLE t3 (a int DEFAULT nosuchfn());",
            "function nosuchfn() does not exist",
        ),
        (
            "CREATE TABLE a (x int); ALTER TABLE a ALTER COLUMN x SET DEFAULT 'abc';",
            "invalid input syntax for type integer: \"abc\"",
        ),
        (
            "CREATE TABLE a (x int); ALTER TABLE a ALTER COLUMN x SET DEFAULT now();",
            "column \"x\" is of type integer but default expression is of type timestamp with time zone",
        ),
        (
            "CREATE TABLE a (x int); ALTER TABLE a ADD COLUMN y int DEFAULT now();",
            "column \"y\" is of type integer but default expression is of type timestamp with time zone",
        ),
        (
            "CREATE DOMAIN d AS int DEFAULT 'abc';",
            "invalid input syntax for type integer: \"abc\"",
        ),
        (
            "CREATE DOMAIN d2 AS int DEFAULT now();",
            "column \"d2\" is of type integer but default expression is of type timestamp with time zone",
        ),
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(msg), "{sql}\n  got: {err}");
    }
}

#[test]
fn assignment_compatible_defaults_are_accepted() {
    // PG 18 accepts all of these (assignment casts, untyped literals, NULL).
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int DEFAULT 1.5, b text DEFAULT 5, c int DEFAULT '7',
                         d int[] DEFAULT '{}', e date DEFAULT now(), f bigint DEFAULT 1,
                         g int DEFAULT NULL, h bool DEFAULT 'yes', i numeric DEFAULT 2::bigint,
                         j timestamptz DEFAULT now(), k uuid DEFAULT gen_random_uuid());",
    )]);
}

// ── Column collation defaults to the type's (GetColumnDefCollation) ─────────

#[test]
fn domain_collation_reaches_its_columns() {
    // PG 18: t.a's attcollation is the domain's "C"; an explicit COLLATE
    // wins.
    let db = build_db(&[(
        "0001.sql",
        "CREATE DOMAIN d AS varchar(5) COLLATE \"C\";
         CREATE TABLE t (a d, b d COLLATE \"POSIX\");",
    )]);
    let info = db.analyze("SELECT a, b FROM t").unwrap();
    let colls: Vec<Option<String>> = info
        .columns
        .iter()
        .map(|c| match &c.pg_type {
            Type::Domain { collation, .. } => collation.clone(),
            other => panic!("expected a domain, got {other:?}"),
        })
        .collect();
    assert_eq!(colls, vec![Some("C".to_owned()), Some("POSIX".to_owned())]);
}

#[test]
fn view_columns_keep_their_expression_collation() {
    // PG 18: the view column has attcollation "C", like the table's.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE b (t text COLLATE \"C\");
         CREATE VIEW vb AS SELECT t FROM b;
         CREATE TYPE comp AS (n text COLLATE \"C\");",
    )]);
    let info = db.analyze("SELECT t FROM vb").unwrap();
    assert_cols(
        &info,
        vec![cn("t", basic_with_collation("pg_catalog", "text", "C"))],
    );
}

#[test]
fn casts_keep_their_operand_collation() {
    // PG 19 (assign_collations_walker): a cast's result takes its operand's
    // collation — `name`'s "C" through a cast to varchar, the default
    // collation of a text expression through a cast to name — and only an
    // operand without one takes the result type's (PostGIS's
    // geometry_columns and raster_overviews views).
    let db = build_db(&[(
        "0001.sql",
        "CREATE VIEW v AS SELECT current_database()::varchar(256) AS a,
                                 split_part('x.y', '.', 1)::name AS b,
                                 relname::text AS c,
                                 'x'::name AS d,
                                 1::text::name AS e
                          FROM pg_class;",
    )]);
    let info = db.analyze("SELECT a, b, c, d, e FROM v").unwrap();
    let colls: Vec<Option<String>> = info
        .columns
        .iter()
        .map(|c| match &c.pg_type {
            Type::Basic { collation, .. } => collation.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        colls,
        [
            Some("C".to_owned()),
            None,
            Some("C".to_owned()),
            Some("C".to_owned()),
            None
        ]
    );
}

#[test]
fn create_table_as_needs_a_derived_collation() {
    // PG 18 (42P22): a UNION ALL column whose arms carry different implicit
    // collations has none, which a table or view column can't store. A
    // COLLATE, or an arm with a non-conflicting collation, settles it.
    let setup = r#"CREATE TABLE c1 (b text COLLATE "C");
                   CREATE TABLE c2 (b text COLLATE "POSIX");
                   CREATE TABLE c3 (b text);"#;
    for (stmt, msg) in [
        (
            "CREATE TABLE test_u AS SELECT b FROM c1 UNION ALL SELECT b FROM c2;",
            r#"no collation was derived for column "b" with collatable type text"#,
        ),
        (
            "CREATE TABLE test_u AS SELECT b FROM c1 UNION ALL SELECT b FROM c2 WITH NO DATA;",
            r#"no collation was derived for column "b" with collatable type text"#,
        ),
        (
            "CREATE MATERIALIZED VIEW test_u AS SELECT b FROM c1 UNION ALL SELECT b FROM c2;",
            r#"no collation was derived for column "b" with collatable type text"#,
        ),
        (
            "CREATE TABLE test_u AS SELECT ARRAY[b] FROM c1 UNION ALL SELECT ARRAY[b] FROM c2;",
            r#"no collation was derived for column "array" with collatable type text[]"#,
        ),
        (
            "CREATE VIEW test_u AS SELECT b FROM c1 UNION ALL SELECT b FROM c2;",
            r#"could not determine which collation to use for view column "b""#,
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            r#"CREATE TABLE t4 AS SELECT b COLLATE "C" AS b FROM c1 UNION ALL SELECT b FROM c2;
               CREATE TABLE t5 AS SELECT b FROM c1 UNION ALL SELECT b FROM c3;
               CREATE TABLE t7 AS (SELECT b FROM c1 UNION ALL SELECT b FROM c2)
                                  UNION ALL SELECT b FROM c1;
               CREATE VIEW v8 AS SELECT upper(b) FROM (SELECT b FROM c1 UNION ALL
                                                      SELECT b FROM c2) s;"#,
        ),
    ]);
}

#[test]
fn create_table_as_takes_the_parsed_collation() {
    // CREATE TABLE AS / SELECT INTO with data take their columns from the
    // planned query (ExecCreateTableAs), but since PostgreSQL 19 the
    // planner relabels a CASE, COALESCE or NULLIF it folds to keep its
    // parsed collation (applyRelabelType): a column is collated as parse
    // analysis derived it, with data or WITH NO DATA, as a view or a
    // materialized view is.
    let setup = r#"CREATE TABLE c1 (b text COLLATE "C", v varchar(20) COLLATE "C");
                   CREATE TABLE c2 (b text COLLATE "POSIX");"#;
    let fold = "CASE WHEN true THEN c1.b ELSE c2.b END";
    let no_collation =
        |ty: &str| format!(r#"no collation was derived for column "x" with collatable type {ty}"#);
    for (stmt, msg) in [
        (
            format!("CREATE TABLE t AS SELECT {fold} AS x FROM c1, c2;"),
            no_collation("text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT {fold} AS x FROM c1, c2 WITH DATA;"),
            no_collation("text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT {fold} AS x FROM c1, c2 WITH NO DATA;"),
            no_collation("text"),
        ),
        (
            format!("SELECT {fold} AS x INTO t FROM c1, c2;"),
            no_collation("text"),
        ),
        (
            format!("CREATE MATERIALIZED VIEW t AS SELECT {fold} AS x FROM c1, c2;"),
            no_collation("text"),
        ),
        (
            format!("CREATE VIEW t AS SELECT {fold} AS x FROM c1, c2;"),
            r#"could not determine which collation to use for view column "x""#.into(),
        ),
        (
            "CREATE TABLE t AS SELECT CASE WHEN false THEN c1.b ELSE c2.b END AS x FROM c1, c2;"
                .into(),
            no_collation("text"),
        ),
        (
            "CREATE TABLE t AS SELECT CASE WHEN NULL THEN c1.b WHEN true THEN c2.b END AS x \
             FROM c1, c2;"
                .into(),
            no_collation("text"),
        ),
        (
            "CREATE TABLE t AS SELECT CASE WHEN false THEN c1.b || c2.b END AS x FROM c1, c2;"
                .into(),
            no_collation("text"),
        ),
        (
            "CREATE TABLE t AS SELECT CASE WHEN 1 = 1 THEN c1.b ELSE c2.b END AS x FROM c1, c2;"
                .into(),
            no_collation("text"),
        ),
        (
            "CREATE TABLE t AS SELECT CASE WHEN true THEN c1.v ELSE c2.b END AS x FROM c1, c2;"
                .into(),
            no_collation("text"),
        ),
        (
            "CREATE TABLE t AS SELECT COALESCE('a', c1.b, c2.b) AS x FROM c1, c2;".into(),
            no_collation("text"),
        ),
        (
            "CREATE TABLE t AS SELECT COALESCE(NULL, c1.b, c2.b) AS x FROM c1, c2;".into(),
            no_collation("text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT ({fold})::varchar AS x FROM c1, c2;"),
            no_collation("character varying"),
        ),
        (
            format!("CREATE TABLE t AS SELECT ({fold})::text AS x FROM c1, c2;"),
            no_collation("text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT (SELECT {fold} FROM c1, c2) AS x;"),
            no_collation("text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT ARRAY(SELECT {fold} FROM c1, c2) AS x;"),
            no_collation("text[]"),
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", &stmt)]).expect_err(&stmt);
        assert!(err.to_string().starts_with(&msg), "{stmt}\n  got: {err}");
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            r#"CREATE TABLE a1 AS SELECT CASE WHEN false THEN c1.b ELSE 'x' END AS x FROM c1;
               CREATE TABLE a2 AS SELECT COALESCE(NULL, 'a', c1.b) AS x FROM c1, c2;
               CREATE TABLE a3 AS SELECT CASE WHEN 1 = 1 THEN c1.b ELSE 'x' END AS x FROM c1;
               CREATE TABLE a4 AS SELECT CASE WHEN 1 = 1 THEN 'x' ELSE c1.b END AS x FROM c1;
               CREATE TABLE a5 AS SELECT CASE WHEN true THEN s.b ELSE 'x' END AS x
                                  FROM (SELECT c1.b || c2.b AS b FROM c1, c2) s;
               CREATE TABLE a6 AS SELECT CASE WHEN true THEN s.b ELSE 'x' END AS x
                                  FROM (SELECT b FROM c1 UNION ALL SELECT b FROM c2) s;
               CREATE TABLE a7 AS SELECT CASE WHEN true THEN s.b ELSE 'x' END AS x
                                  FROM (SELECT c1.b || c2.b AS b FROM c1, c2) s
                                  WITH NO DATA;"#,
        ),
    ]);
    let collated = |c: &str| basic_with_collation("pg_catalog", "text", c);
    for (table, ty) in [
        ("a1", collated("C")),
        ("a2", collated("C")),
        ("a3", collated("C")),
        ("a4", collated("C")),
        ("a5", text()),
        ("a6", text()),
        ("a7", text()),
    ] {
        let info = db.analyze(&format!("SELECT x FROM {table}")).unwrap();
        assert_cols(&info, vec![cn("x", ty)]);
    }
}

#[test]
fn create_table_as_over_a_subquery_takes_the_parsed_collation() {
    // A pulled-up subquery's or inlined CTE's output, or a trivial
    // subquery scan the planner removes, is collated as the subquery's
    // target list was parsed (PostgreSQL 19 keeps a folded CASE's
    // collation); an outer node over it derives its own.
    let setup = r#"CREATE TABLE c1 (b text COLLATE "C");
                   CREATE TABLE c2 (b text COLLATE "POSIX");"#;
    let fold = "CASE WHEN true THEN c1.b ELSE c2.b END";
    let no_collation = r#"no collation was derived for column "x" with collatable type text"#;
    for stmt in [
        format!("CREATE TABLE t AS SELECT x FROM (SELECT {fold} AS x FROM c1, c2 OFFSET 0) s;"),
        format!("CREATE TABLE t AS SELECT x FROM (SELECT {fold} AS x FROM c1, c2) s;"),
        format!("CREATE TABLE t AS WITH s AS (SELECT {fold} AS x FROM c1, c2) SELECT x FROM s;"),
        format!("CREATE TABLE t AS SELECT (s).x FROM (SELECT {fold} AS x FROM c1, c2) s;"),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", &stmt)]).expect_err(&stmt);
        assert!(
            err.to_string().starts_with(no_collation),
            "{stmt}\n  got: {err}"
        );
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            &format!(
                "CREATE TABLE a1 AS SELECT CASE WHEN true THEN x END AS x
                                   FROM (SELECT {fold} AS x FROM c1, c2 OFFSET 0) s;"
            ),
        ),
    ]);
    let info = db.analyze("SELECT x FROM a1").unwrap();
    assert_cols(&info, vec![cn("x", text())]);
}

#[test]
fn create_table_as_over_virtual_generated_columns_takes_the_parsed_collation() {
    // The planner replaces a virtual generated column by its expression
    // (expand_virtual_generated_columns) and folds what reads it, but a
    // folded CASE or COALESCE keeps its parsed collation (PostgreSQL 19).
    let setup = r#"CREATE TABLE g (s int, b text COLLATE "C",
                                   k bool GENERATED ALWAYS AS (true) VIRTUAL,
                                   w text GENERATED ALWAYS AS ('k') VIRTUAL,
                                   z int GENERATED ALWAYS AS (NULL::int) VIRTUAL);
                   CREATE TABLE c2 (b text COLLATE "POSIX");"#;
    let no_collation = r#"no collation was derived for column "x" with collatable type text"#;
    for stmt in [
        "CREATE TABLE t AS SELECT CASE WHEN g.k THEN g.b ELSE c2.b END AS x FROM g, c2;",
        "CREATE TABLE t AS SELECT CASE WHEN g.z > 0 THEN g.b ELSE c2.b END AS x FROM g, c2;",
        "CREATE TABLE t AS SELECT COALESCE(g.w, g.b, c2.b) AS x FROM g, c2;",
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(
            err.to_string().starts_with(no_collation),
            "{stmt}\n  got: {err}"
        );
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE a1 AS SELECT COALESCE(g.k::text, g.b) AS x FROM g;
             CREATE TABLE a2 AS SELECT CASE WHEN g.k THEN g.b ELSE 'x' END AS x FROM g;",
        ),
    ]);
    let collated = basic_with_collation("pg_catalog", "text", "C");
    for table in ["a1", "a2"] {
        let info = db.analyze(&format!("SELECT x FROM {table}")).unwrap();
        assert_cols(&info, vec![cn("x", collated.clone())]);
    }
}

#[test]
fn a_folded_case_column_keeps_its_parsed_collation() {
    // PostgreSQL 19: CREATE TABLE AS stores a CASE the planner folds with
    // its parsed collation ("C" here, whichever branch it picks), which
    // then conflicts with another implicit collation like any other.
    let setup = r#"CREATE TABLE c1 (b text COLLATE "C");
                   CREATE TABLE c2 (b text COLLATE "POSIX");
                   CREATE TABLE t AS SELECT CASE WHEN 'a' = 'a' THEN 'x' ELSE c1.b END AS x FROM c1;
                   CREATE TABLE t4 AS SELECT CASE WHEN 'a' = 'a' THEN c1.b ELSE 'x' END AS x FROM c1;"#;
    let db = build_db(&[("0001.sql", setup)]);
    let collated = basic_with_collation("pg_catalog", "text", "C");
    for table in ["t", "t4"] {
        let info = db.analyze(&format!("SELECT x FROM {table}")).unwrap();
        assert_cols(&info, vec![cn("x", collated.clone())]);
    }
    let err = try_apply(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE VIEW v AS SELECT t.x || c2.b AS y FROM t, c2;",
        ),
    ])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with(r#"could not determine which collation to use for view column "y""#),
        "got: {err}"
    );
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            r#"CREATE TABLE ch4 (x text COLLATE "C") INHERITS (t4);
               CREATE TABLE l4 (LIKE t4);
               CREATE TABLE ch6 (x text COLLATE "C") INHERITS (l4);
               CREATE TABLE p (x text COLLATE "C");
               ALTER TABLE t4 INHERIT p;
               CREATE TYPE ct AS (x text COLLATE "C");
               CREATE TABLE t8 AS SELECT CASE WHEN 'a' = 'a' THEN c1.b ELSE 'x' END AS x FROM c1;
               ALTER TABLE t8 OF ct;"#,
        ),
    ]);
    // ALTER COLUMN TYPE gives the column its type's default collation.
    let err = try_apply(&[(
        "0001.sql",
        r#"CREATE TABLE c1 (b text COLLATE "C");
           CREATE TABLE t AS SELECT CASE WHEN 'a' = 'a' THEN 'x' ELSE c1.b END AS x FROM c1;
           ALTER TABLE t ALTER COLUMN x TYPE text;
           CREATE TABLE ch (x text COLLATE "C") INHERITS (t);"#,
    )])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with(r#"column "x" has a collation conflict"#),
        "got: {err}"
    );
}

#[test]
fn a_column_without_a_collation_stays_without_one() {
    // PG 18: a column with no collation (exprCollation InvalidOid) — two
    // conflicting implicit collations met, or a UNION ALL of them — is read
    // through a subquery, CTE or join as a Var of strength NONE: it stays
    // without a collation where it is passed through as is (a no-op cast,
    // a scalar sublink, `*`), and a table, view or materialized view can't
    // store it. A node over it with a collatable result (a function, an
    // operator, a coercion to another type, COALESCE, ARRAY[...]) takes
    // its type's default; any implicit collation beside it wins. A
    // conflict, unlike it, bubbles up through every node. (A join on
    // conflicting collations fails as it runs, so those tables are created
    // WITH NO DATA.)
    let setup = r#"CREATE TABLE c1 (b text COLLATE "C");
                   CREATE TABLE c2 (b text COLLATE "POSIX");
                   CREATE TABLE c3 (b text);
                   CREATE DOMAIN d AS text;
                   CREATE DOMAIN dc AS text COLLATE "C";"#;
    let u = "(SELECT b FROM c1 UNION ALL SELECT b FROM c2)";
    let no_collation = |column: &str, ty: &str| {
        format!(r#"no collation was derived for column "{column}" with collatable type {ty}"#)
    };
    for (stmt, msg) in [
        (
            format!("CREATE TABLE t AS SELECT b FROM {u} s;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE TABLE t AS WITH s AS {u} SELECT b FROM s;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT * FROM {u} s;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT (s).b FROM {u} s;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT s.b::text AS a FROM {u} s;"),
            no_collation("a", "text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT s.b::d AS a FROM {u} s;"),
            no_collation("a", "d"),
        ),
        (
            format!("CREATE TABLE t AS SELECT (SELECT s.b) AS a FROM {u} s;"),
            no_collation("a", "text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT b FROM {u} s GROUP BY b;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT b FROM {u} s UNION ALL SELECT b FROM {u} s2;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE TABLE t AS SELECT b FROM {u} s UNION SELECT b FROM {u} s2;"),
            no_collation("b", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT c1.b || c2.b AS x FROM c1, c2;".into(),
            no_collation("x", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT x FROM (SELECT c1.b || c2.b AS x FROM c1, c2) s;".into(),
            no_collation("x", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT upper(c1.b || c2.b) AS x FROM c1, c2;".into(),
            no_collation("x", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT (c1.b || c2.b)::d AS x FROM c1, c2;".into(),
            no_collation("x", "d"),
        ),
        (
            "CREATE TABLE t AS SELECT NULLIF(c1.b, c2.b) AS x FROM c1, c2;".into(),
            no_collation("x", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT GREATEST(c1.b, c2.b) AS x FROM c1, c2;".into(),
            no_collation("x", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT CASE WHEN c1.b > '' THEN c1.b ELSE c2.b END AS x \
             FROM c1, c2;"
                .into(),
            no_collation("x", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT ARRAY[c1.b, c2.b] AS r FROM c1, c2;".into(),
            no_collation("r", "text[]"),
        ),
        (
            "CREATE TABLE t AS SELECT (ARRAY[c1.b || c2.b])[1] AS r FROM c1, c2;".into(),
            no_collation("r", "text"),
        ),
        // A plain arm's conflict beats the other arm's implicit collation.
        (
            "CREATE TABLE t AS SELECT c1.b || c2.b FROM c1, c2 UNION ALL SELECT b FROM c3;".into(),
            no_collation("?column?", "text"),
        ),
        (
            "CREATE TABLE t AS SELECT b FROM c1 FULL JOIN c2 USING (b) WITH NO DATA;".into(),
            no_collation("b", "text"),
        ),
        (
            "CREATE TABLE t AS VALUES ((SELECT b FROM c1)), ((SELECT b FROM c2));".into(),
            no_collation("column1", "text"),
        ),
        (
            "CREATE TABLE t AS WITH RECURSIVE r(b) AS (SELECT c1.b || c2.b FROM c1, c2 \
             UNION ALL SELECT b FROM r WHERE false) SELECT b FROM r;"
                .into(),
            no_collation("b", "text"),
        ),
        (
            format!("SELECT b INTO t FROM {u} s;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE MATERIALIZED VIEW t AS SELECT b FROM {u} s;"),
            no_collation("b", "text"),
        ),
        (
            format!("CREATE VIEW t AS SELECT b FROM {u} s;"),
            r#"could not determine which collation to use for view column "b""#.into(),
        ),
        (
            "CREATE VIEW t AS SELECT c1.b || c2.b AS x FROM c1, c2;".into(),
            r#"could not determine which collation to use for view column "x""#.into(),
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", &stmt)]).expect_err(&stmt);
        assert!(err.to_string().starts_with(&msg), "{stmt}\n  got: {err}");
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            &format!(
                r#"CREATE TABLE a1 AS SELECT upper(b) AS b FROM {u} s;
                   CREATE TABLE a2 AS SELECT s.b::varchar AS b FROM {u} s;
                   CREATE TABLE a3 AS SELECT COALESCE(s.b, 'x') AS b FROM {u} s;
                   CREATE TABLE a4 AS SELECT COALESCE(s.b, s.b) AS b FROM {u} s;
                   CREATE TABLE a5 AS SELECT ARRAY[s.b] AS b FROM {u} s;
                   CREATE TABLE a6 AS SELECT max(s.b) AS b FROM {u} s;
                   CREATE TABLE a7 AS SELECT s.b COLLATE "C" AS b FROM {u} s;
                   CREATE TABLE a8 AS SELECT s.b || c1.b AS b FROM {u} s, c1;
                   CREATE TABLE a9 AS SELECT b FROM {u} s UNION ALL SELECT b FROM c3;
                   CREATE TABLE a10 AS SELECT s.b::dc AS b FROM {u} s;
                   CREATE TABLE a11 AS SELECT x AS b FROM (SELECT c1.b || c2.b AS x FROM c1, c2) s
                                       UNION ALL SELECT b FROM c1;
                   CREATE TABLE a12 AS SELECT (c1.b || c2.b) || 'x' COLLATE "POSIX" AS b
                                       FROM c1, c2;
                   CREATE TABLE a13 AS SELECT b FROM c1 JOIN c2 USING (b) WITH NO DATA;
                   CREATE TABLE a14 AS SELECT b FROM c1 RIGHT JOIN c2 USING (b) WITH NO DATA;
                   CREATE TABLE a15 AS SELECT b FROM c1 FULL JOIN c3 USING (b);
                   CREATE TABLE a16 AS SELECT x AS b FROM c1, LATERAL (VALUES (c1.b)) v(x);
                   CREATE TABLE a17 AS VALUES ((SELECT b FROM c1)), ('x');
                   CREATE VIEW a18 AS SELECT upper(c1.b) || s.b AS b FROM {u} s, c1;"#
            ),
        ),
    ]);
    let collated = |c: &str| basic_with_collation("pg_catalog", "text", c);
    for (table, ty) in [
        ("a1", text()),
        ("a2", basic("pg_catalog", "varchar")),
        ("a3", text()),
        ("a4", text()),
        ("a6", text()),
        ("a7", collated("C")),
        ("a8", collated("C")),
        ("a9", text()),
        ("a11", collated("C")),
        ("a12", collated("POSIX")),
        ("a13", collated("C")),
        ("a14", collated("POSIX")),
        ("a15", collated("C")),
        ("a16", collated("C")),
        ("a18", collated("C")),
    ] {
        let info = db.analyze(&format!("SELECT b FROM {table}")).unwrap();
        assert_cols(&info, vec![cn("b", ty)]);
    }
    let info = db.analyze("SELECT b FROM a10").unwrap();
    assert_eq!(info.columns.len(), 1);
    let info = db.analyze("SELECT column1 FROM a17").unwrap();
    assert_cols(&info, vec![cn("column1", collated("C"))]);
}

#[test]
fn a_sublink_without_a_collation_is_an_implicit_none() {
    // PG 18 (assign_collations_walker, T_Query): a scalar or ARRAY sublink
    // takes its subquery's column collation at strength IMPLICIT, even when
    // that column has none (InvalidOid). Unlike a Var of strength NONE, it
    // beats the default collation, bubbles up through every collatable node
    // over it (a function, an operator, a cast, CASE, COALESCE, ARRAY[...],
    // a subscript, a VALUES column it is merged into) and conflicts with any
    // other non-default implicit collation; only an explicit COLLATE settles
    // it. A Var reading it through a subquery is of strength NONE, so a
    // node over that Var takes its type's default.
    let setup = r#"CREATE TABLE c1 (b text COLLATE "C");
                   CREATE TABLE c2 (b text COLLATE "POSIX");
                   CREATE DOMAIN d AS text;"#;
    let u = "(SELECT b FROM c1 UNION ALL SELECT b FROM c2)";
    let sub = format!("(SELECT x.b FROM {u} x LIMIT 1)");
    let arr = format!("ARRAY(SELECT x.b FROM {u} x)");
    let no_collation =
        |ty: &str| format!(r#"no collation was derived for column "a" with collatable type {ty}"#);
    for (query, ty) in [
        (format!("SELECT unnest({arr}) AS a"), "text"),
        (format!("SELECT * FROM unnest({arr}) AS a"), "text"),
        (format!("SELECT {arr} || ARRAY['a'] AS a"), "text[]"),
        (format!("SELECT {arr} AS a"), "text[]"),
        (format!("SELECT {arr}::text[] AS a"), "text[]"),
        (format!("SELECT ({arr})[1] AS a"), "text"),
        (format!("SELECT array_append({arr}, 'q') AS a"), "text[]"),
        (format!("SELECT upper({sub}) AS a"), "text"),
        (format!("SELECT {sub} || 'q' AS a"), "text"),
        (format!("SELECT {sub} || c1.b AS a FROM c1"), "text"),
        (format!("SELECT {sub}::varchar AS a"), "character varying"),
        (format!("SELECT {sub}::d AS a"), "d"),
        // A Var reading it has strength NONE, and no collation either.
        (format!("SELECT s.a FROM (SELECT {sub} AS a) s"), "text"),
        (format!("SELECT COALESCE({sub}, 'q') AS a"), "text"),
        (
            format!("SELECT CASE WHEN true THEN {sub} ELSE 'q' END AS a"),
            "text",
        ),
        (format!("SELECT ARRAY[{sub}] AS a"), "text[]"),
        (format!("SELECT unnest(ARRAY[{sub}]) AS a"), "text"),
        (format!("SELECT {sub} AS a UNION ALL SELECT 'q'"), "text"),
        (format!("SELECT 'q' AS a UNION ALL SELECT {sub}"), "text"),
        (
            format!("SELECT v.a FROM (VALUES ({sub}), ('q')) v(a)"),
            "text",
        ),
        (
            format!("SELECT v.a FROM (VALUES ('q'), ({sub})) v(a)"),
            "text",
        ),
        (
            format!("SELECT v.a FROM (VALUES ({sub}), ('q'::text)) v(a)"),
            "text",
        ),
        (
            format!("SELECT v.a FROM (VALUES ({sub}), (NULL)) v(a)"),
            "text",
        ),
        (
            format!("SELECT v.a FROM (VALUES ({sub}), (upper('q'))) v(a)"),
            "text",
        ),
        (
            format!("SELECT v.a FROM (VALUES ({sub}), ((SELECT b FROM c1 LIMIT 1))) v(a)"),
            "text",
        ),
    ] {
        let stmt = format!("CREATE TABLE t AS {query} WITH NO DATA;");
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", &stmt)]).expect_err(&stmt);
        assert!(
            err.to_string().starts_with(&no_collation(ty)),
            "{stmt}\n  got: {err}"
        );
    }
    for query in [
        format!("SELECT v.a FROM (VALUES ({sub}), ('q')) v(a)"),
        format!("SELECT unnest({arr}) AS a"),
    ] {
        let stmt = format!("CREATE VIEW t AS {query};");
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", &stmt)]).expect_err(&stmt);
        assert!(
            err.to_string()
                .starts_with(r#"could not determine which collation to use for view column "a""#),
            "{stmt}\n  got: {err}"
        );
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            &format!(
                r#"CREATE TABLE a1 AS SELECT {sub} COLLATE "C" AS a WITH NO DATA;
                   CREATE TABLE a2 AS SELECT {sub} || ('q' COLLATE "POSIX") AS a WITH NO DATA;
                   CREATE TABLE a4 AS SELECT upper(s.a) AS a FROM (SELECT {sub} AS a) s
                                      WITH NO DATA;
                   CREATE TABLE a5 AS SELECT length({sub}) AS a WITH NO DATA;
                   CREATE TABLE a6 AS SELECT unnest({arr}) COLLATE "C" AS a WITH NO DATA;
                   CREATE TABLE a7 AS SELECT v.a FROM (VALUES ({sub} COLLATE "POSIX"), ('q')) v(a)
                                      WITH NO DATA;
                   CREATE TABLE a8 AS SELECT (SELECT b FROM c1 LIMIT 1) || 'q' AS a WITH NO DATA;"#
            ),
        ),
    ]);
    let collated = |c: &str| basic_with_collation("pg_catalog", "text", c);
    for (table, ty) in [
        ("a1", collated("C")),
        ("a2", collated("POSIX")),
        ("a4", text()),
        ("a5", basic("pg_catalog", "int4")),
        ("a6", collated("C")),
        ("a7", collated("POSIX")),
        ("a8", collated("C")),
    ] {
        let info = db.analyze(&format!("SELECT a FROM {table}")).unwrap();
        assert_cols(&info, vec![cn("a", ty)]);
    }
}

#[test]
fn a_scalar_from_function_column_takes_the_calls_collation() {
    // addRangeTableEntryForFunction (PG 18): a scalar result's column (one
    // OUT parameter included) has exprCollation(funcexpr), the collation
    // the call derives from its arguments — none when they conflict.
    let setup = r#"CREATE TABLE c1 (b text COLLATE "C");
                   CREATE TABLE c2 (b text COLLATE "POSIX");"#;
    let stmt =
        "CREATE TABLE t AS SELECT a FROM c1, c2, unnest(ARRAY[c1.b || c2.b]) a WITH NO DATA;";
    let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
    assert!(
        err.to_string()
            .starts_with(r#"no collation was derived for column "a" with collatable type text"#),
        "{stmt}\n  got: {err}"
    );
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE f1 AS SELECT a FROM c1, unnest(ARRAY[c1.b]) a WITH NO DATA;
             CREATE TABLE f2 AS SELECT a FROM c1, upper(c1.b) a WITH NO DATA;
             CREATE TABLE f4 AS SELECT a FROM c1, unnest(ARRAY[c1.b], ARRAY[1]) a(a, n)
                                WITH NO DATA;
             CREATE TABLE f5 AS SELECT a FROM c1, regexp_split_to_table(c1.b, ',') a
                                WITH NO DATA;
             CREATE TABLE f6 AS SELECT a FROM c1, ROWS FROM (upper(c1.b), lower('x')) a(a, z)
                                WITH NO DATA;
             CREATE TABLE f7 AS SELECT a FROM c1, unnest(ARRAY[c1.b]) WITH ORDINALITY a(a, o)
                                WITH NO DATA;
             CREATE TABLE f8 AS SELECT lower('x') AS a FROM c1 WITH NO DATA;",
        ),
    ]);
    let collated = basic_with_collation("pg_catalog", "text", "C");
    for table in ["f1", "f2", "f4", "f5", "f6", "f7"] {
        let info = db.analyze(&format!("SELECT a FROM {table}")).unwrap();
        assert_cols(&info, vec![cn("a", collated.clone())]);
    }
    let info = db.analyze("SELECT a FROM f8").unwrap();
    assert_cols(&info, vec![cn("a", text())]);
}

#[test]
fn collatable_index_and_partition_expressions_need_a_collation() {
    // ComputeIndexAttrs / ComputePartitionAttrs (PG 18): a collatable key
    // expression without a collation can't be indexed unless the key's
    // COLLATE clause names one; a partition key expression needs its own
    // (CheckAttributeType runs before the clause applies).
    let setup = r#"CREATE TABLE ix (x text COLLATE "C", y text COLLATE "POSIX");"#;
    for (stmt, msg) in [
        (
            "CREATE INDEX ON ix ((x || y));",
            "could not determine which collation to use for index expression",
        ),
        (
            "CREATE INDEX ON ix (upper(x || y));",
            "could not determine which collation to use for index expression",
        ),
        (
            "ALTER TABLE ix ADD EXCLUDE USING btree ((x || y) WITH =);",
            "could not determine which collation to use for index expression",
        ),
        (
            r#"CREATE TABLE px (x text COLLATE "C", y text COLLATE "POSIX")
               PARTITION BY RANGE ((x || y));"#,
            "no collation was derived for partition key column 1 with collatable type text",
        ),
        (
            r#"CREATE TABLE px (x text COLLATE "C", y text COLLATE "POSIX")
               PARTITION BY RANGE (x, (x || y) COLLATE "C");"#,
            "no collation was derived for partition key column 2 with collatable type text",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            r#"CREATE INDEX ON ix ((x || y) COLLATE "C");
               CREATE INDEX ON ix ((x || 'a'));
               CREATE INDEX ON ix (((x || y) COLLATE "POSIX"));
               CREATE INDEX ON ix (length(x || y));
               ALTER TABLE ix ADD EXCLUDE USING btree ((x || y) COLLATE "C" WITH =);
               CREATE TABLE px (x text COLLATE "C", y text COLLATE "POSIX")
                 PARTITION BY RANGE (((x || y) COLLATE "C"));
               CREATE TABLE px2 (x text COLLATE "C") PARTITION BY RANGE ((x || 'a'));"#,
        ),
    ]);
}

#[test]
fn inherited_storage_modes_must_agree() {
    // MergeInheritedAttribute / MergeChildAttribute (PG 18, 42804): an
    // inherited column's storage mode is its parent's `attstorage`, its
    // type's default included, and two parents must agree; a LIKE ...
    // INCLUDING STORAGE column merged with it must too. A local STORAGE
    // clause is ignored there — not even checked — and the column keeps
    // the inherited mode. ALTER COLUMN ... SET STORAGE reaches the
    // descendants unless ONLY.
    let setup = "CREATE TABLE a (x text STORAGE external);
                 CREATE TABLE b (x text STORAGE main);
                 CREATE TABLE d (x text);
                 CREATE TABLE e (x text STORAGE main);";
    let inherited = r#"inherited column "x" has a storage parameter conflict"#;
    let local = r#"column "x" has a storage parameter conflict"#;
    for (stmt, msg) in [
        ("CREATE TABLE c () INHERITS (a, b);", inherited),
        ("CREATE TABLE c () INHERITS (a, d);", inherited),
        ("CREATE TABLE c () INHERITS (d, a);", inherited),
        ("CREATE TABLE c (x text) INHERITS (b, a);", inherited),
        (
            "CREATE TABLE c (LIKE b INCLUDING STORAGE) INHERITS (a);",
            local,
        ),
        ("CREATE TABLE c (LIKE d INCLUDING ALL) INHERITS (a);", local),
        (
            "ALTER TABLE d ALTER COLUMN x SET STORAGE main;
             CREATE TABLE c () INHERITS (d, a);",
            inherited,
        ),
        // The mode a child inherited, kept over its own STORAGE clause.
        (
            "CREATE TABLE k (x text STORAGE main) INHERITS (a);
             CREATE TABLE c () INHERITS (k, b);",
            inherited,
        ),
        // SET STORAGE recurses to the children, unless ONLY.
        (
            "CREATE TABLE k () INHERITS (d);
             ALTER TABLE d ALTER COLUMN x SET STORAGE external;
             CREATE TABLE c () INHERITS (k, b);",
            inherited,
        ),
        (
            "CREATE TABLE k () INHERITS (d);
             ALTER TABLE ONLY d ALTER COLUMN x SET STORAGE external;
             CREATE TABLE c () INHERITS (k, a);",
            inherited,
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE a1 (x text) INHERITS (a);
             CREATE TABLE a2 (x text STORAGE main) INHERITS (a);
             CREATE TABLE a3 (x text STORAGE bogus) INHERITS (a);
             CREATE TABLE a4 (LIKE b) INHERITS (a);
             CREATE TABLE a5 () INHERITS (b, e);
             CREATE TABLE a6 (LIKE a INCLUDING STORAGE) INHERITS (a);
             CREATE TABLE a7 (LIKE d INCLUDING STORAGE) INHERITS (d);
             CREATE TABLE a8 () INHERITS (a2, a);
             CREATE TABLE a9 (LIKE b INCLUDING STORAGE);
             CREATE TABLE a10 () INHERITS (a9, e);
             CREATE TABLE k () INHERITS (d);
             ALTER TABLE d ALTER COLUMN x SET STORAGE main;
             CREATE TABLE a11 () INHERITS (k, b);
             CREATE TABLE k2 () INHERITS (d);
             ALTER TABLE ONLY d ALTER COLUMN x SET STORAGE external;
             CREATE TABLE a12 () INHERITS (k2, b);",
        ),
    ]);
}

#[test]
fn inherited_compression_methods_must_agree() {
    // MergeInheritedAttribute / MergeChildAttribute (PG 18, 42804): two
    // definitions setting different compression methods conflict — an
    // explicit `default` too; an unset one takes the other's method.
    let setup = "CREATE TABLE cm1 (f1 text COMPRESSION pglz);
                 CREATE TABLE cm2 (f1 text COMPRESSION lz4);
                 CREATE TABLE cm3 (f1 text);";
    for stmt in [
        "CREATE TABLE cminh () INHERITS (cm1, cm2);",
        "CREATE TABLE cminh (f1 text) INHERITS (cm1, cm2);",
        "CREATE TABLE cminh (f1 text COMPRESSION lz4) INHERITS (cm1);",
        "CREATE TABLE cminh (f1 text COMPRESSION default) INHERITS (cm1);",
        "CREATE TABLE cminh (LIKE cm2 INCLUDING COMPRESSION) INHERITS (cm1);",
        // The method a child inherited, added or was set to later.
        "CREATE TABLE c (f1 text COMPRESSION pglz) INHERITS (cm1, cm3);
         CREATE TABLE cminh () INHERITS (c, cm2);",
        "CREATE TABLE c (); ALTER TABLE c ADD COLUMN f1 text COMPRESSION lz4;
         CREATE TABLE cminh () INHERITS (cm1, c);",
        "CREATE TABLE p (); CREATE TABLE c () INHERITS (p);
         ALTER TABLE p ADD COLUMN f1 text COMPRESSION lz4;
         CREATE TABLE cminh () INHERITS (c, cm1);",
        "ALTER TABLE cm3 ALTER COLUMN f1 SET COMPRESSION lz4;
         CREATE TABLE cminh () INHERITS (cm1, cm3);",
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(
            err.to_string()
                .starts_with(r#"column "f1" has a compression method conflict"#),
            "{stmt}\n  got: {err}"
        );
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE a1 () INHERITS (cm1, cm3);
             CREATE TABLE a2 () INHERITS (cm3, cm2);
             CREATE TABLE a3 (f1 text COMPRESSION pglz) INHERITS (cm1);
             CREATE TABLE a4 (LIKE cm2) INHERITS (cm1);
             CREATE TABLE a5 (f1 text COMPRESSION lz4); ALTER TABLE a5 ALTER f1 TYPE text;
             CREATE TABLE a6 () INHERITS (cm1, a5);
             CREATE TABLE a7 (f1 text COMPRESSION lz4);
             ALTER TABLE a7 ALTER f1 SET COMPRESSION default;
             CREATE TABLE a8 () INHERITS (cm1, a7);
             ALTER TABLE cm2 INHERIT cm1;",
        ),
    ]);
}

#[test]
fn inherited_column_collation_must_match() {
    // PG 18: 42P21 column "x" has a collation conflict ("C" versus "default").
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE s2 (x text COLLATE \"C\"); CREATE TABLE c7 (x text) INHERITS (s2);",
        )]),
        DdlError::Parse(_),
        "column \"x\" has a collation conflict",
    );
}

// ── CREATE TABLE column / key validations (transformColumnDefinition & co.) ─

#[test]
fn create_table_column_definition_conflicts_are_rejected() {
    for (sql, msg) in [
        (
            "CREATE TABLE t1 (a int PRIMARY KEY, b int PRIMARY KEY);",
            "multiple primary keys for table \"t1\" are not allowed",
        ),
        (
            "CREATE TABLE t1 (a int PRIMARY KEY, b int, PRIMARY KEY (b));",
            "multiple primary keys for table \"t1\" are not allowed",
        ),
        (
            "CREATE TABLE t2 (id text GENERATED ALWAYS AS IDENTITY);",
            "identity column type must be smallint, integer, or bigint",
        ),
        (
            "CREATE TABLE t3 (a int, b int GENERATED ALWAYS AS (a) STORED, c int GENERATED ALWAYS AS (b) STORED);",
            "cannot use generated column \"b\" in column generation expression",
        ),
        (
            "CREATE TABLE t4 (a int, b int DEFAULT 1 GENERATED ALWAYS AS (a) STORED);",
            "both default and generation expression specified for column \"b\" of table \"t4\"",
        ),
        (
            "CREATE TABLE t5 (a int DEFAULT 1 GENERATED ALWAYS AS IDENTITY);",
            "both default and identity specified for column \"a\" of table \"t5\"",
        ),
        (
            "CREATE TABLE m3 (id int) PARTITION BY RANGE (nosuch);",
            "column \"nosuch\" named in partition key does not exist",
        ),
        (
            "CREATE TABLE m (id int PRIMARY KEY, d date) PARTITION BY RANGE (d);",
            "PRIMARY KEY constraint on partitioned table must include all partitioning columns",
        ),
        (
            "CREATE TABLE m2 (id int, d date, UNIQUE (id)) PARTITION BY RANGE (d);",
            "UNIQUE constraint on partitioned table must include all partitioning columns",
        ),
        (
            "CREATE TABLE m4 (id int, d date) PARTITION BY RANGE (d);
             CREATE UNIQUE INDEX ON m4 (id);",
            "UNIQUE constraint on partitioned table must include all partitioning columns",
        ),
        (
            "CREATE TABLE m5 (id int, d date) PARTITION BY RANGE (d);
             ALTER TABLE m5 ADD PRIMARY KEY (id);",
            "PRIMARY KEY constraint on partitioned table must include all partitioning columns",
        ),
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(msg), "{sql}\n  got: {err}");
    }
    // A key covering the partition columns is fine.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE m (id int, d date, PRIMARY KEY (id, d)) PARTITION BY RANGE (d);
         CREATE TABLE s (id smallint GENERATED BY DEFAULT AS IDENTITY, b bigint GENERATED ALWAYS AS IDENTITY);",
    )]);
}

#[test]
fn set_returning_functions_are_rejected_in_defaults() {
    // EXPR_KIND_COLUMN_DEFAULT / EXPR_KIND_FUNCTION_DEFAULT forbid
    // set-returning functions (check_srf_call_placement, 0A000).
    for sql in [
        "CREATE TABLE t2 (a int DEFAULT generate_series(1, 2));",
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT generate_series(1, 2);",
        "CREATE DOMAIN d AS int DEFAULT generate_series(1, 2);",
        "CREATE FUNCTION f(x int DEFAULT generate_series(1, 2)) RETURNS int \
         LANGUAGE sql AS 'SELECT x';",
    ] {
        let err = try_apply(&[("0001.sql", "CREATE TABLE t (a int);"), ("0002.sql", sql)])
            .expect_err(sql);
        assert!(
            err.to_string()
                .starts_with("set-returning functions are not allowed in DEFAULT expressions"),
            "{sql}\n  got: {err}"
        );
    }
}

#[test]
fn columns_may_not_have_a_pseudo_type() {
    // CheckAttributeType: CREATE TABLE, CREATE TABLE AS and views alike.
    for (sql, msg) in [
        (
            "CREATE TABLE b (c record);",
            "column \"c\" has pseudo-type record",
        ),
        (
            "CREATE TABLE b (c anyelement);",
            "column \"c\" has pseudo-type anyelement",
        ),
        (
            "CREATE TABLE b (c cstring);",
            "column \"c\" has pseudo-type cstring",
        ),
        (
            "CREATE TABLE b (c unknown);",
            "column \"c\" has pseudo-type unknown",
        ),
        (
            "CREATE TABLE b (c void);",
            "column \"c\" has pseudo-type void",
        ),
        (
            "CREATE TABLE b AS SELECT row(1, 2) AS c;",
            "column \"c\" has pseudo-type record",
        ),
        (
            "CREATE TABLE b AS SELECT pg_sleep(0) AS c;",
            "column \"c\" has pseudo-type void",
        ),
        (
            "CREATE VIEW b AS SELECT row(1, 2) AS c;",
            "column \"c\" has pseudo-type record",
        ),
        (
            "CREATE VIEW v AS SELECT 1 AS a;
             CREATE OR REPLACE VIEW v AS SELECT 1 AS a, row(1, 2) AS c;",
            "column \"c\" has pseudo-type record",
        ),
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(msg), "{sql}\n  got: {err}");
    }
    // An output column still untyped is stored as text
    // (resolveTargetListUnknowns), not as the pseudo-type unknown.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE b AS SELECT 'x' AS c, NULL AS d;
         CREATE VIEW v AS SELECT NULL AS d;",
    )]);
    for sql in ["SELECT c, d FROM b", "SELECT d FROM v"] {
        let q = db.analyze(sql).unwrap();
        assert!(q.columns.iter().all(|c| c.pg_type == text()), "{sql}");
    }
}

#[test]
fn column_storage_and_compression_must_suit_the_type() {
    // BuildDescForRelation (GetAttributeStorage / GetAttributeCompression)
    // in CREATE TABLE and ADD COLUMN, as ALTER COLUMN SET does.
    for (sql, msg) in [
        (
            "CREATE TABLE t (a int COMPRESSION pglz);",
            "column data type integer does not support compression",
        ),
        (
            "CREATE TABLE t (a text STORAGE EXTERNAL, b int STORAGE MAIN);",
            "column data type integer can only have storage PLAIN",
        ),
        (
            "CREATE TABLE t (a int); ALTER TABLE t ADD COLUMN d int COMPRESSION pglz;",
            "column data type integer does not support compression",
        ),
        (
            "CREATE TABLE t (a int); ALTER TABLE t ADD COLUMN d text COMPRESSION zz;",
            "invalid compression method \"zz\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(msg), "{sql}\n  got: {err}");
    }
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int COMPRESSION default, b int STORAGE plain,
                         c text STORAGE main COMPRESSION lz4);
         ALTER TABLE t ADD COLUMN d text STORAGE external COMPRESSION pglz;",
    )]);
}

#[test]
fn columns_may_not_take_a_system_column_name() {
    // CheckAttributeNamesTypes / check_for_column_name_collision (even
    // under IF NOT EXISTS); views and composite types have no system
    // columns.
    for (sql, msg) in [
        (
            "CREATE TABLE t2 (oid int, xmin int);",
            "column name \"xmin\" conflicts with a system column name",
        ),
        (
            "CREATE TABLE t (a int); ALTER TABLE t ADD COLUMN xmin int;",
            "column name \"xmin\" conflicts with a system column name",
        ),
        (
            "CREATE TABLE t (a int); ALTER TABLE t ADD COLUMN IF NOT EXISTS ctid int;",
            "column name \"ctid\" conflicts with a system column name",
        ),
        (
            "CREATE TABLE t3 AS SELECT 1 AS xmin;",
            "column name \"xmin\" conflicts with a system column name",
        ),
        (
            "CREATE MATERIALIZED VIEW m AS SELECT 1 AS cmax;",
            "column name \"cmax\" conflicts with a system column name",
        ),
    ] {
        let err = try_apply(&[("0001.sql", sql)]).expect_err(sql);
        assert!(err.to_string().starts_with(msg), "{sql}\n  got: {err}");
    }
    build_db(&[(
        "0001.sql",
        "CREATE VIEW v AS SELECT 1 AS xmin;
         CREATE TYPE ct AS (xmin int);
         ALTER TYPE ct ADD ATTRIBUTE ctid int;",
    )]);
}

#[test]
fn create_table_as_execute_runs_a_prepared_statement() {
    // prepare.c: PREPARE analyzes and keeps the query, EXECUTE (also as
    // CREATE TABLE AS EXECUTE) checks its arguments against the parameter
    // types, DEALLOCATE forgets it.
    let setup = "PREPARE s AS SELECT 1 AS c;
                 PREPARE p2(int, text) AS SELECT $1 AS a, $2 AS b, $3::bool AS c;
                 PREPARE u(int) AS SELECT $1 + 1 AS x;
                 CREATE TABLE t (x int);
                 PREPARE i AS INSERT INTO t VALUES (1);";
    for (stmt, msg) in [
        (
            "PREPARE s AS SELECT 2;",
            "prepared statement \"s\" already exists",
        ),
        (
            "PREPARE bad AS SELECT nope;",
            "column \"nope\" does not exist",
        ),
        (
            "CREATE TABLE b AS EXECUTE p2(1, 'x');",
            "wrong number of parameters for prepared statement \"p2\"",
        ),
        (
            "CREATE TABLE b AS EXECUTE p2('z', 'x', true);",
            "invalid input syntax for type integer: \"z\"",
        ),
        (
            "CREATE TABLE b AS EXECUTE u(now());",
            "parameter $1 of type timestamp with time zone cannot be coerced to the expected \
             type integer",
        ),
        (
            "CREATE TABLE b AS EXECUTE nope;",
            "prepared statement \"nope\" does not exist",
        ),
        (
            "EXECUTE nope;",
            "prepared statement \"nope\" does not exist",
        ),
        (
            "DEALLOCATE nope;",
            "prepared statement \"nope\" does not exist",
        ),
        (
            "DEALLOCATE s; EXECUTE s;",
            "prepared statement \"s\" does not exist",
        ),
        (
            "CREATE TABLE b AS EXECUTE i;",
            "prepared statement is not a SELECT",
        ),
        (
            "PREPARE r AS SELECT row(1, 2) AS c; CREATE TABLE b AS EXECUTE r;",
            "column \"c\" has pseudo-type record",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE b AS EXECUTE s;
             CREATE TABLE b2 AS EXECUTE p2(1.5, 'x', true);
             CREATE TABLE b3 (y) AS EXECUTE u(1);
             EXECUTE i;
             DEALLOCATE ALL;
             PREPARE s AS SELECT 2;",
        ),
    ]);
    assert_cols(
        &db.analyze("SELECT c FROM b").unwrap(),
        vec![cn("c", int4())],
    );
    assert_cols(
        &db.analyze("SELECT * FROM b2").unwrap(),
        vec![cn("a", int4()), cn("b", text()), cn("c", bool_ty())],
    );
    assert_cols(
        &db.analyze("SELECT y FROM b3").unwrap(),
        vec![cn("y", int4())],
    );
}

#[test]
fn partition_bound_values_are_coerced_to_the_key_type() {
    // transformPartitionBoundValue coerces a bound to the key type and
    // evaluates it: an integer overflowing the key's type fails, a numeric
    // rounds, and values equal once coerced ('t' and true, '1' and 1.2 for
    // an integer) are one value.
    let setup = "CREATE TABLE p (a smallint) PARTITION BY RANGE (a);
                 CREATE TABLE c3 PARTITION OF p FOR VALUES FROM (1.4) TO (3.5);
                 CREATE TABLE q (a bool) PARTITION BY LIST (a);
                 CREATE TABLE q1 PARTITION OF q FOR VALUES IN (true);
                 CREATE TABLE q4 PARTITION OF q FOR VALUES IN ('off');
                 CREATE TABLE r (a int) PARTITION BY LIST (a);
                 CREATE TABLE r1 PARTITION OF r FOR VALUES IN (1);
                 CREATE TABLE r4 PARTITION OF r FOR VALUES IN (' 2 ', 2);";
    for (stmt, msg) in [
        (
            "CREATE TABLE c1 PARTITION OF p FOR VALUES FROM (10) TO (100000);",
            "smallint out of range",
        ),
        (
            "CREATE TABLE c7 PARTITION OF p FOR VALUES FROM (32767.6) TO (MAXVALUE);",
            "smallint out of range",
        ),
        (
            "CREATE TABLE r6 PARTITION OF r FOR VALUES IN (3000000000);",
            "integer out of range",
        ),
        (
            "CREATE TABLE c4 PARTITION OF p FOR VALUES FROM (1) TO (2);",
            "partition \"c4\" would overlap partition \"c3\"",
        ),
        (
            "CREATE TABLE q2 PARTITION OF q FOR VALUES IN ('t');",
            "partition \"q2\" would overlap partition \"q1\"",
        ),
        (
            "CREATE TABLE q3 PARTITION OF q FOR VALUES IN ('yes');",
            "partition \"q3\" would overlap partition \"q1\"",
        ),
        (
            "CREATE TABLE q5 PARTITION OF q FOR VALUES IN (false);",
            "partition \"q5\" would overlap partition \"q4\"",
        ),
        (
            "CREATE TABLE r2 PARTITION OF r FOR VALUES IN ('1');",
            "partition \"r2\" would overlap partition \"r1\"",
        ),
        (
            "CREATE TABLE r3 PARTITION OF r FOR VALUES IN (1.2);",
            "partition \"r3\" would overlap partition \"r1\"",
        ),
        (
            "CREATE TABLE r5 PARTITION OF r FOR VALUES IN (2);",
            "partition \"r5\" would overlap partition \"r4\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE c6 PARTITION OF p FOR VALUES FROM (4.4) TO (6);
             CREATE TABLE r7 PARTITION OF r FOR VALUES IN (2.5e0);",
        ),
    ]);
}

#[test]
fn partition_bound_strings_take_the_key_columns_modifier() {
    // transformPartitionBoundValue coerces a bound to the key column's
    // type *and* modifier: a varchar(n) / char(n) value loses the blanks
    // past its length (more is an error), and a char(n) one compares
    // without its trailing blanks. A cast with a modifier of its own
    // applies it first ('bc'::char(1) is 'b').
    let setup = "CREATE TABLE q (k varchar(2)) PARTITION BY LIST (k);
                 CREATE TABLE q1 PARTITION OF q FOR VALUES IN ('ab   ');
                 CREATE TABLE r (k char(3)) PARTITION BY LIST (k);
                 CREATE TABLE r1 PARTITION OF r FOR VALUES IN ('a');
                 CREATE TABLE s (k text) PARTITION BY LIST (k);
                 CREATE TABLE s1 PARTITION OF s FOR VALUES IN ('bc'::char(1));";
    for (stmt, msg) in [
        (
            "CREATE TABLE q2 PARTITION OF q FOR VALUES IN ('abc');",
            "value too long for type character varying(2)",
        ),
        (
            "CREATE TABLE q2 PARTITION OF q FOR VALUES IN ('xyz'::text);",
            "value too long for type character varying(2)",
        ),
        (
            "CREATE TABLE q2 PARTITION OF q FOR VALUES IN ('ab');",
            "partition \"q2\" would overlap partition \"q1\"",
        ),
        (
            "CREATE TABLE r2 PARTITION OF r FOR VALUES IN ('a  ');",
            "partition \"r2\" would overlap partition \"r1\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE q2 PARTITION OF q FOR VALUES IN ('xy  '::text);
             CREATE TABLE s2 PARTITION OF s FOR VALUES IN ('bc');",
        ),
    ]);
}

#[test]
fn a_partition_keys_operator_class_is_its_notion_of_equality_and_order() {
    // ComputePartitionAttrs records the key's operator class (partclass):
    // DefineIndex requires a unique / primary key / exclusion index on a
    // partitioned table to use its family's equality operator, and bounds
    // compare with its comparison (text_pattern_ops: bytes).
    let setup = "CREATE TYPE c AS (x int);
                 CREATE TABLE p (a c) PARTITION BY RANGE (a record_image_ops);
                 CREATE TABLE q (a c) PARTITION BY RANGE (a);
                 CREATE TABLE r (t text) PARTITION BY RANGE (t text_pattern_ops);
                 CREATE TABLE r1 PARTITION OF r FOR VALUES FROM ('a') TO ('c');";
    let uncovered = |kind: &str| {
        format!("{kind} constraint on partitioned table must include all partitioning columns")
    };
    for (stmt, msg) in [
        ("CREATE UNIQUE INDEX ON p (a);", uncovered("UNIQUE")),
        (
            "ALTER TABLE p ADD PRIMARY KEY (a);",
            uncovered("PRIMARY KEY"),
        ),
        (
            "CREATE UNIQUE INDEX ON q (a record_image_ops);",
            uncovered("UNIQUE"),
        ),
        (
            "CREATE TABLE p2 (a c, UNIQUE (a)) PARTITION BY RANGE (a record_image_ops);",
            uncovered("UNIQUE"),
        ),
        (
            "ALTER TABLE p ADD CONSTRAINT e EXCLUDE USING btree (a WITH =);",
            "cannot match partition key to index on column \"a\" using non-equal operator \"=\""
                .into(),
        ),
        (
            "CREATE TABLE r2 PARTITION OF r FOR VALUES FROM ('b') TO ('d');",
            "partition \"r2\" would overlap partition \"r1\"".into(),
        ),
        (
            "CREATE TABLE r3 PARTITION OF r FOR VALUES FROM ('e') TO ('d');",
            "empty range bound specified for partition \"r3\"".into(),
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(&msg), "{stmt}\n  got: {err}");
    }
    build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE UNIQUE INDEX ON p (a record_image_ops);
             CREATE UNIQUE INDEX ON q (a);
             CREATE TABLE h (t text) PARTITION BY HASH (t text_pattern_ops);
             CREATE UNIQUE INDEX ON h (t);
             CREATE TABLE r4 PARTITION OF r FOR VALUES FROM ('c') TO ('d');",
        ),
    ]);
}

#[test]
fn partition_bound_dates_drop_the_time_of_day() {
    // date_in reads '2020-01-01 10:00' as 2020-01-01: c2's upper bound is
    // c1's lower one, so the two don't overlap, and a row on 2020-01-01
    // lands in c1 (PG 19.0 accepts all of it).
    let setup = "CREATE TABLE p (d date, x int) PARTITION BY RANGE (d);
                 CREATE TABLE c1 PARTITION OF p FOR VALUES FROM ('2020-01-01 05:00') TO ('2020-01-02');";
    let db = build_db(&[
        ("0001.sql", setup),
        (
            "0002.sql",
            "CREATE TABLE c2 PARTITION OF p FOR VALUES FROM ('2019-12-01') TO ('2020-01-01 10:00');",
        ),
    ]);
    db.analyze("INSERT INTO p VALUES ('2020-01-01', 1)")
        .expect("2020-01-01 is in c1");
    // And one date written twice is one list value.
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE l (d date) PARTITION BY LIST (d);
         CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('2020-01-01');
         CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('2020-01-01 10:00');",
    )])
    .expect_err("l2 overlaps l1");
    assert!(
        err.to_string()
            .starts_with("partition \"l2\" would overlap partition \"l1\""),
        "got: {err}"
    );
}

/// `stmt` fails after `setup` with an error starting with `msg`.
#[track_caller]
fn bound_rejected(setup: &str, stmt: &str, msg: &str) {
    let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
    assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
}

/// `stmt` applies after `setup`.
#[track_caller]
fn bound_accepted(setup: &str, stmt: &str) {
    try_apply(&[("0001.sql", setup), ("0002.sql", stmt)])
        .unwrap_or_else(|e| panic!("{stmt}\n  got: {e}"));
}

#[test]
fn partition_bound_casts_with_a_type_modifier_apply_it() {
    // transformTypeCast reads a literal with typmod -1 and then applies the
    // cast's modifier with explicit-cast semantics: `varchar(2)` truncates,
    // `char(3)` pads; a `char(n)` value cast to text loses its trailing
    // blanks (rtrim1); the key's own modifier comes last. PG 19.0 rejects
    // each pair below as overlapping.
    let overlap = |t: &str| format!("partition \"{t}2\" would overlap partition \"{t}1\"");
    let setup = "CREATE TABLE a (k text) PARTITION BY LIST (k);
                 CREATE TABLE a1 PARTITION OF a FOR VALUES IN ('abc'::varchar(2));
                 CREATE TABLE b (k text) PARTITION BY LIST (k);
                 CREATE TABLE b1 PARTITION OF b FOR VALUES IN ('a'::char(3));
                 CREATE TABLE c (k char(3)) PARTITION BY LIST (k);
                 CREATE TABLE c1 PARTITION OF c FOR VALUES IN ('a'::text);
                 CREATE TABLE d (k interval day) PARTITION BY LIST (k);
                 CREATE TABLE d1 PARTITION OF d FOR VALUES IN ('1 day 12:00:00');
                 CREATE TABLE e (k text COLLATE \"C\") PARTITION BY LIST (k);
                 CREATE TABLE e1 (k text COLLATE \"C\");
                 ALTER TABLE e ATTACH PARTITION e1 FOR VALUES IN ('a'::char(3));
                 CREATE TABLE e2 (k text COLLATE \"C\");
                 CREATE TABLE f (k interval) PARTITION BY LIST (k);
                 CREATE TABLE f1 PARTITION OF f FOR VALUES IN ('1 day 12:34:56'::interval hour to minute);";
    for (stmt, t) in [
        ("CREATE TABLE a2 PARTITION OF a FOR VALUES IN ('ab');", "a"),
        ("CREATE TABLE b2 PARTITION OF b FOR VALUES IN ('a');", "b"),
        ("CREATE TABLE c2 PARTITION OF c FOR VALUES IN ('a');", "c"),
        (
            "CREATE TABLE d2 PARTITION OF d FOR VALUES IN ('1 day');",
            "d",
        ),
        (
            "ALTER TABLE e ATTACH PARTITION e2 FOR VALUES IN ('a');",
            "e",
        ),
        (
            "CREATE TABLE f2 PARTITION OF f FOR VALUES IN ('1 day 12:34');",
            "f",
        ),
    ] {
        bound_rejected(setup, stmt, &overlap(t));
    }
    // What the modifier keeps apart stays apart.
    for stmt in [
        "CREATE TABLE a2 PARTITION OF a FOR VALUES IN ('abc');",
        "CREATE TABLE a2 PARTITION OF a FOR VALUES IN ('abc'::varchar(3));",
        "CREATE TABLE b2 PARTITION OF b FOR VALUES IN ('a ');",
        "CREATE TABLE c2 PARTITION OF c FOR VALUES IN ('b'::char(1));",
        "CREATE TABLE d2 PARTITION OF d FOR VALUES IN ('2 days');",
        "ALTER TABLE e ATTACH PARTITION e2 FOR VALUES IN ('a '::varchar(2));",
        "CREATE TABLE f2 PARTITION OF f FOR VALUES IN ('1 day 12:34:56');",
    ] {
        bound_accepted(setup, stmt);
    }
}

#[test]
fn partition_bound_dates_are_read_through_casts_and_in_any_style() {
    // A bound is coerced to the key's date type (timestamp_date,
    // date_timestamp, timestamptz_timestamp in the migration's TimeZone)
    // and its text read in the migration's DateStyle: PG 19.0 rejects each.
    let setup = "CREATE TABLE l (d date) PARTITION BY LIST (d);
                 CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('2024-01-01');
                 CREATE TABLE p (d date NOT NULL, v text) PARTITION BY RANGE (d);
                 CREATE TABLE c1 (d date NOT NULL, v text);
                 ALTER TABLE p ATTACH PARTITION c1
                     FOR VALUES FROM ('2024-01-01 12:00'::timestamp) TO ('2024-02-01');
                 CREATE TABLE c2 (d date NOT NULL, v text);
                 CREATE TABLE ts (t timestamp) PARTITION BY LIST (t);
                 CREATE TABLE ts1 PARTITION OF ts FOR VALUES IN ('2024-01-01 00:00:00');
                 CREATE TABLE tr (t timestamp) PARTITION BY RANGE (t);
                 CREATE TABLE tr1 PARTITION OF tr
                     FOR VALUES FROM (DATE '2024-01-01') TO (DATE '2024-02-01');";
    let overlap = |a: &str, b: &str| format!("partition \"{a}\" would overlap partition \"{b}\"");
    for (stmt, msg) in [
        (
            "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('2024-01-01 12:00:00'::timestamp);",
            overlap("l2", "l1"),
        ),
        (
            "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('Jan 1 2024');",
            overlap("l2", "l1"),
        ),
        (
            "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('2024-01-01 20:00-03'::timestamptz);",
            overlap("l2", "l1"),
        ),
        (
            "ALTER TABLE p ATTACH PARTITION c2 FOR VALUES FROM ('2024-01-15') TO ('2024-03-01');",
            overlap("c2", "c1"),
        ),
        (
            "CREATE TABLE ts2 PARTITION OF ts FOR VALUES IN ('2024-01-01 00:00:00 +00'::timestamptz);",
            overlap("ts2", "ts1"),
        ),
        (
            "CREATE TABLE ts2 PARTITION OF ts FOR VALUES IN (DATE '2024-01-01');",
            overlap("ts2", "ts1"),
        ),
        (
            "CREATE TABLE tr2 PARTITION OF tr FOR VALUES FROM ('2024-01-31 23:59') TO ('2024-03-01');",
            overlap("tr2", "tr1"),
        ),
        (
            "SET DateStyle = 'SQL, DMY';
             CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('01/01/2024');",
            overlap("l2", "l1"),
        ),
        (
            "SET DateStyle = 'ISO, YMD';
             CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('24/1/1');",
            overlap("l2", "l1"),
        ),
    ] {
        bound_rejected(setup, stmt, &msg);
    }
    for stmt in [
        "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('2024-01-02 00:00:00'::timestamp);",
        "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('Jan 2 2024');",
        "ALTER TABLE p ATTACH PARTITION c2 FOR VALUES FROM ('2024-02-01') TO ('2024-03-01');",
        "CREATE TABLE ts2 PARTITION OF ts FOR VALUES IN ('2024-01-01 12:00'::timestamp);",
        "CREATE TABLE ts2 PARTITION OF ts FOR VALUES IN ('2024-01-01 00:00:00 +01'::timestamptz);",
        "CREATE TABLE tr2 PARTITION OF tr FOR VALUES FROM ('2024-02-01') TO ('2024-03-01');",
        // '02/01/2024' is February 1st under DMY, January 2nd under MDY.
        "SET DateStyle = 'ISO, DMY';
         CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('02/01/2024');",
        "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('01/02/2024');",
        // Read in a zone whose offset changed over time: not known here.
        "SET TIME ZONE 'America/New_York';
         CREATE TABLE ts2 PARTITION OF ts FOR VALUES IN ('2024-01-01 06:00:00 +00'::timestamptz);",
    ] {
        bound_accepted(setup, stmt);
    }
}

#[test]
fn a_timestamptz_bound_without_a_zone_is_read_in_the_migrations_time_zone() {
    let setup = "CREATE TABLE t (a timestamptz) PARTITION BY LIST (a);";
    for zone in [
        "SET TIME ZONE INTERVAL '-05:00' HOUR TO MINUTE;",
        "SET TIME ZONE -5;",
        "SET timezone TO 'Etc/GMT+5';",
    ] {
        bound_rejected(
            setup,
            &format!(
                "{zone}
                 CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('2024-01-01 00:00:00');
                 CREATE TABLE t2 PARTITION OF t FOR VALUES IN ('2024-01-01 05:00:00+00');"
            ),
            "partition \"t2\" would overlap partition \"t1\"",
        );
        bound_accepted(
            setup,
            &format!(
                "{zone}
                 CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('2024-01-01 00:00:00');
                 CREATE TABLE t2 PARTITION OF t FOR VALUES IN ('2024-01-01 00:00:00+00');"
            ),
        );
    }
    // A zone with daylight saving time, in the session or in the text, is
    // not known here: such a value is never taken to overlap another.
    for stmt in [
        "SET timezone TO 'America/New_York';
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('2024-01-01 00:00:00');
         CREATE TABLE t2 PARTITION OF t FOR VALUES IN ('2024-01-01 06:00:00+00');",
        "CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('2024-01-01 00:00:00 America/New_York');
         CREATE TABLE t2 PARTITION OF t FOR VALUES IN ('2024-01-01 06:00:00+00');",
    ] {
        bound_accepted(setup, stmt);
    }
}

#[test]
fn numeric_partition_bounds_compare_at_any_size_and_the_keys_precision() {
    let empty = "empty range bound specified for partition \"t1\"";
    for (key, bound) in [
        ("numeric", "FROM (1e18) TO (1e18)"),
        ("numeric", "FROM (1e18) TO (999999999999999999)"),
        (
            "numeric",
            "FROM (0.0000000000000000001) TO (0.0000000000000000001)",
        ),
        (
            "numeric",
            "FROM (123456789012345678901234567890) TO (1.2e29)",
        ),
        ("numeric(5,2)", "FROM (1.5) TO (1.5)"),
        ("numeric(5,2)", "FROM (1.501) TO (1.504)"),
        ("numeric(5,2)", "FROM ('1.499'::numeric(4,3)) TO (1.5)"),
    ] {
        bound_rejected(
            &format!("CREATE TABLE t (a {key}) PARTITION BY RANGE (a);"),
            &format!("CREATE TABLE t1 PARTITION OF t FOR VALUES {bound};"),
            empty,
        );
    }
    for (key, bound) in [
        ("numeric", "FROM (1e18) TO (1000000000000000001)"),
        (
            "numeric",
            "FROM (0.0000000000000000001) TO (0.0000000000000000002)",
        ),
        ("numeric(5,2)", "FROM (1.5) TO (1.51)"),
        ("numeric(5,2)", "FROM (1.504) TO (1.505)"),
    ] {
        bound_accepted(
            &format!("CREATE TABLE t (a {key}) PARTITION BY RANGE (a);"),
            &format!("CREATE TABLE t1 PARTITION OF t FOR VALUES {bound};"),
        );
    }
}

#[test]
fn float_partition_bounds_read_hexadecimal_and_float4() {
    let overlap = "partition \"t2\" would overlap partition \"t1\"";
    for (key, v1, v2) in [
        ("float8", "'0x10'", "16"),
        ("float8", "'0x1.8p1'", "3"),
        ("float4", "1.5::float4", "1.5"),
        ("float4", "0.1::float8", "'0.1'"),
        ("float8", "0.1::float4", "'0.100000001490116119384765625'"),
    ] {
        bound_rejected(
            &format!(
                "CREATE TABLE t (a {key}) PARTITION BY LIST (a);
                 CREATE TABLE t1 PARTITION OF t FOR VALUES IN ({v1});"
            ),
            &format!("CREATE TABLE t2 PARTITION OF t FOR VALUES IN ({v2});"),
            overlap,
        );
    }
    for (key, v1, v2) in [("float8", "'0x11'", "16"), ("float8", "0.1::float4", "0.1")] {
        bound_accepted(
            &format!(
                "CREATE TABLE t (a {key}) PARTITION BY LIST (a);
                 CREATE TABLE t1 PARTITION OF t FOR VALUES IN ({v1});"
            ),
            &format!("CREATE TABLE t2 PARTITION OF t FOR VALUES IN ({v2});"),
        );
    }
}

#[test]
fn infinite_interval_partition_bounds_compare() {
    bound_rejected(
        "CREATE TABLE t (a interval) PARTITION BY RANGE (a);",
        "CREATE TABLE t1 PARTITION OF t FOR VALUES FROM ('infinity') TO ('infinity');",
        "empty range bound specified for partition \"t1\"",
    );
    bound_rejected(
        "CREATE TABLE t (a interval) PARTITION BY RANGE (a);",
        "CREATE TABLE t1 PARTITION OF t FOR VALUES FROM ('infinity') TO ('1 day');",
        "empty range bound specified for partition \"t1\"",
    );
    bound_rejected(
        "CREATE TABLE t (a interval) PARTITION BY LIST (a);
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('infinity');",
        "CREATE TABLE t2 PARTITION OF t FOR VALUES IN ('infinity');",
        "partition \"t2\" would overlap partition \"t1\"",
    );
    bound_accepted(
        "CREATE TABLE t (a interval) PARTITION BY RANGE (a);",
        "CREATE TABLE t1 PARTITION OF t FOR VALUES FROM ('-infinity') TO ('infinity');",
    );
    bound_accepted(
        "CREATE TABLE t (a interval) PARTITION BY LIST (a);
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('infinity');",
        "CREATE TABLE t2 PARTITION OF t FOR VALUES IN ('-infinity');",
    );
}

#[test]
fn a_cast_null_in_a_list_bound_is_the_null_partition() {
    // transformPartitionBoundValue evaluates `NULL::int` to a NULL constant:
    // PG stores the bound as `FOR VALUES IN (NULL)`, so the partition takes
    // NULL and the key read through the parent is nullable.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int) PARTITION BY LIST (a);
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN (NULL::int);
         INSERT INTO t VALUES (NULL);
         CREATE TABLE s (a text) PARTITION BY LIST (a);
         CREATE TABLE s1 PARTITION OF s FOR VALUES IN (NULL::text, 'x');",
    )]);
    assert_cols(
        &db.analyze("SELECT a FROM t").unwrap(),
        vec![cn("a", int4())],
    );
    assert_cols(
        &db.analyze("SELECT a FROM t1").unwrap(),
        vec![cn("a", int4())],
    );
    assert_cols(
        &db.analyze("SELECT a FROM s1").unwrap(),
        vec![cn("a", text())],
    );
    // It is the NULL partition: another one is an overlap.
    for (stmt, msg) in [
        (
            "CREATE TABLE t2 PARTITION OF t FOR VALUES IN (NULL);",
            "partition \"t2\" would overlap partition \"t1\"",
        ),
        (
            "CREATE TABLE t2 PARTITION OF t FOR VALUES IN (CAST(NULL AS bigint));",
            "partition \"t2\" would overlap partition \"t1\"",
        ),
        (
            "CREATE TABLE s2 PARTITION OF s FOR VALUES IN (NULL);",
            "partition \"s2\" would overlap partition \"s1\"",
        ),
    ] {
        let err = try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE t (a int) PARTITION BY LIST (a);
                 CREATE TABLE t1 PARTITION OF t FOR VALUES IN (NULL::int);
                 CREATE TABLE s (a text) PARTITION BY LIST (a);
                 CREATE TABLE s1 PARTITION OF s FOR VALUES IN (NULL::text, 'x');",
            ),
            ("0002.sql", stmt),
        ])
        .expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    // A cast of NULL is still checked against the key type.
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (a int) PARTITION BY LIST (a);
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN (NULL::date);",
    )])
    .expect_err("date is not cast to int");
    assert!(
        err.to_string()
            .starts_with("specified value cannot be cast to type integer for column \"a\""),
        "got: {err}"
    );
}

/// Any other constant expression PostgreSQL evaluates to NULL makes the
/// NULL partition too; the analyzer, which doesn't evaluate it, doesn't take
/// the key for NOT NULL.
#[test]
fn a_list_bound_the_analyzer_does_not_evaluate_may_be_the_null_partition() {
    for bound in ["NULL::int + 0", "abs(NULL::int)"] {
        let db = build_db(&[(
            "0001.sql",
            &format!(
                "CREATE TABLE t (a int) PARTITION BY LIST (a);
                 CREATE TABLE t1 PARTITION OF t FOR VALUES IN ({bound});
                 INSERT INTO t VALUES (NULL);"
            ),
        )]);
        assert_cols(
            &db.analyze("SELECT a FROM t").unwrap(),
            vec![cn("a", int4())],
        );
    }
}

/// A cast NULL in a range bound is a NULL all the same.
#[test]
fn a_cast_null_in_a_range_bound_is_rejected() {
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (a int) PARTITION BY RANGE (a);
         CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (NULL::int) TO (10);",
    )])
    .expect_err("a NULL range bound");
    assert!(
        err.to_string()
            .starts_with("cannot specify NULL in range bound"),
        "got: {err}"
    );
}

#[test]
fn partition_bound_overlaps_are_found_for_every_key_type() {
    // check_new_partition_bound compares bounds with the key's btree
    // comparison, whatever the type, after evaluating them: PG 19.0 rejects
    // each of these.
    for (setup, stmt, msg) in [
        // An expression bound is evaluated (length('abcdef') is 6).
        (
            "CREATE TABLE p (a int) PARTITION BY RANGE (a);
             CREATE TABLE c1 PARTITION OF p FOR VALUES FROM (2) TO (length('abcdef'));",
            "CREATE TABLE c3 PARTITION OF p FOR VALUES FROM (5) TO (7);",
            "partition \"c3\" would overlap partition \"c1\"",
        ),
        // '1 day' = '24 hours' for interval_cmp.
        (
            "CREATE TABLE p (i interval) PARTITION BY LIST (i);
             CREATE TABLE c1 PARTITION OF p FOR VALUES IN ('1 day');",
            "CREATE TABLE c2 PARTITION OF p FOR VALUES IN ('24 hours');",
            "partition \"c2\" would overlap partition \"c1\"",
        ),
        (
            "CREATE TABLE r (i interval) PARTITION BY RANGE (i);",
            "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM ('1 day') TO ('24 hours');",
            "empty range bound specified for partition \"r1\"",
        ),
        // Enum values order by their sort order, not their labels.
        (
            "CREATE TYPE e AS ENUM ('z', 'a', 'm');
             CREATE TABLE p (x e) PARTITION BY RANGE (x);
             CREATE TABLE c1 PARTITION OF p FOR VALUES FROM ('z') TO ('a');",
            "CREATE TABLE c3 PARTITION OF p FOR VALUES FROM ('z') TO ('m');",
            "partition \"c3\" would overlap partition \"c1\"",
        ),
        // 1.0 = 1.00 for numeric_cmp, 0 = -0 for float8.
        (
            "CREATE TABLE n (x numeric) PARTITION BY RANGE (x);",
            "CREATE TABLE n1 PARTITION OF n FOR VALUES FROM (1.0) TO (1.00);",
            "empty range bound specified for partition \"n1\"",
        ),
        (
            "CREATE TABLE f (x float8) PARTITION BY LIST (x);
             CREATE TABLE f1 PARTITION OF f FOR VALUES IN (0);",
            "CREATE TABLE f2 PARTITION OF f FOR VALUES IN ('-0');",
            "partition \"f2\" would overlap partition \"f1\"",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
}

#[test]
fn partition_bounds_written_as_expressions_are_compared_by_value() {
    // (key type, a partition's bound, an overlapping one, one apart)
    for (key, bound, same, other) in [
        ("int", "5", "abs(-5)", "abs(-5) + 1"),
        ("bigint", "10", "length('abcde') * 2", "1 << 4"),
        ("numeric", "1.50", "round(1.5, 3)", "sqrt(4::numeric)"),
        ("numeric(4,1)", "1.24", "1.2", "1.25"),
        ("float8", "0.5", "1 / 2.0", "'-0'"),
        ("float4", "0.1", "'0.1'::float4", "'0.2'"),
        ("text", "'ab'", "'a' || 'b'", "upper('ab')"),
        ("varchar(3)", "'ab'", "substr('cab', 2)", "'abc'"),
        ("char(4)", "'ab'", "'ab  '", "'abc'"),
        ("\"char\"", "'abc'", "'axx'", "'b'"),
        ("name", "'t'", "lower('T')", "'u'"),
        ("bool", "true", "1 = 1", "NOT true"),
        ("bytea", "'\\x6162'", "'ab'", "sha256('ab')"),
        (
            "uuid",
            "'00000000-0000-0000-0000-00000000000a'",
            "'{0000000000000000000000000000000A}'",
            "uuid(repeat('0', 32))",
        ),
        ("inet", "'10.0.0.1'", "'10.0.0.0'::inet + 1", "'10.0.0.1/8'"),
        (
            "macaddr",
            "'08:00:2b:01:02:03'",
            "'08002b-010203'",
            "'08:00:2b:01:02:04'",
        ),
        ("bit(3)", "'101'", "B'100' | B'001'", "~ B'101'"),
        ("int[]", "'{1,2}'", "ARRAY[1] || 2", "'{{1,2}}'"),
        ("int4range", "'[1,3)'", "'(0,2]'", "int4range(1, 4)"),
        (
            "jsonb",
            "'{\"a\":1,\"b\":2}'",
            "'{\"b\":2, \"a\":1.0}'",
            "'{\"a\":1}'",
        ),
        (
            "date",
            "'2024-03-01'",
            "date '2024-02-29' + 1",
            "make_date(2024, 2, 29)",
        ),
        (
            "timestamp",
            "'2024-03-01'",
            "date '2024-02-29' + interval '24 hours'",
            "'2024-03-01 1:00'",
        ),
        (
            "time",
            "'13:00'",
            "time '12:00' + interval '1 hour'",
            "'1:00'",
        ),
        (
            "interval",
            "'1 day'",
            "interval '12 hours' * 2",
            "'1 month'",
        ),
        ("mood", "'ok'", "'ok'::mood", "'sad'"),
    ] {
        let setup = format!(
            "CREATE TYPE mood AS ENUM ('sad', 'ok');
             CREATE TABLE p (k {key}) PARTITION BY LIST (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES IN ({bound});"
        );
        let apart = format!("CREATE TABLE p2 PARTITION OF p FOR VALUES IN ({other});");
        if let Err(e) = try_apply(&[("0001.sql", &setup), ("0002.sql", &apart)]) {
            panic!("{key}: {bound}, {other}\n  got: {e}");
        }
        let overlapping = format!("CREATE TABLE p2 PARTITION OF p FOR VALUES IN ({same});");
        let err = try_apply(&[("0001.sql", &setup), ("0002.sql", &overlapping)])
            .expect_err(&format!("{key}: {bound}, {same}"))
            .to_string();
        assert!(
            err.starts_with("partition \"p2\" would overlap partition \"p1\""),
            "{key}: {bound}, {same}\n  got: {err}"
        );
    }
}

#[test]
fn a_partition_bound_that_fails_is_refused_with_its_error() {
    for (key, bound, message) in [
        ("int", "1 / 0", "division by zero"),
        (
            "numeric",
            "sqrt(-1::numeric)",
            "cannot take square root of a negative number",
        ),
        ("numeric(3,1)", "99.9 + 0.1", "numeric field overflow"),
        ("int2", "40000", "smallint out of range"),
        (
            "date",
            "make_date(2024, 2, 30)",
            "date field value out of range: 2024-02-30",
        ),
        (
            "varchar(2)",
            "'ab' || 'c'",
            "value too long for type character varying(2)",
        ),
        (
            "text",
            "repeat('a', 3)::int::text",
            "invalid input syntax for type integer: \"aaa\"",
        ),
        ("jsonb", "'{'", "invalid input syntax for type json"),
    ] {
        let sql = format!(
            "CREATE TABLE p (k {key}) PARTITION BY LIST (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES IN ({bound});"
        );
        let err = try_apply(&[("0001.sql", &sql)])
            .expect_err(&sql)
            .to_string();
        assert!(err.starts_with(message), "{key}: {bound}\n  got: {err}");
    }
}

#[test]
fn a_partition_bound_not_known_refuses_nothing() {
    // Each differs from the other on a server: in what the analyzer can't
    // tell, no overlap is one.
    for (key, one, other) in [
        // libm's last bits.
        ("float8", "sin(1)", "cos(1)"),
        // A function of the migrations'.
        ("int", "f(1)", "f(2)"),
        // The locale's.
        ("text", "upper('i')", "upper('é')"),
        ("text", "current_schema()", "'x'"),
    ] {
        let sql = format!(
            "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql IMMUTABLE RETURN $1 + 1;
             CREATE TABLE p (k {key}) PARTITION BY LIST (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES IN ({one});
             CREATE TABLE p2 PARTITION OF p FOR VALUES IN ({other});"
        );
        if let Err(e) = try_apply(&[("0001.sql", &sql)]) {
            panic!("{key}: {one}, {other}\n  got: {e}");
        }
    }
}

#[test]
fn partition_bounds_compare_as_the_key_type_does() {
    // Each bound is read by the key type's input function, under its
    // typmod, and compared with its btree comparison: PG 19.0 rejects each
    // of these.
    for (setup, stmt, msg) in [
        // timestamp(0) rounds both bounds to 00:00:01.
        (
            "CREATE TABLE p (k timestamp(0)) PARTITION BY RANGE (k);",
            "CREATE TABLE c1 PARTITION OF p
                 FOR VALUES FROM ('2020-01-01 00:00:00.6') TO ('2020-01-01 00:00:01.4');",
            "empty range bound specified for partition \"c1\"",
        ),
        // Explicit offsets: the upper bound is 2019-12-31 22:00 UTC.
        (
            "CREATE TABLE p (k timestamptz) PARTITION BY RANGE (k);",
            "CREATE TABLE c1 PARTITION OF p
                 FOR VALUES FROM ('2020-01-01 00:00+00') TO ('2020-01-01 03:00+05');",
            "empty range bound specified for partition \"c1\"",
        ),
        // No zone: read in the session's TimeZone, UTC (the server's is
        // taken as UTC).
        (
            "CREATE TABLE p (k timestamptz) PARTITION BY RANGE (k);",
            "CREATE TABLE c1 PARTITION OF p
                 FOR VALUES FROM ('2020-01-01 00:00') TO ('2020-01-01 03:00+05');",
            "empty range bound specified for partition \"c1\"",
        ),
        (
            "CREATE TABLE p (k timestamptz) PARTITION BY RANGE (k);
             SET TIME ZONE 'UTC';
             CREATE TABLE c1 PARTITION OF p FOR VALUES FROM ('2020-01-01') TO ('2020-02-01');",
            "CREATE TABLE c2 PARTITION OF p
                 FOR VALUES FROM ('2020-01-31 22:00-01') TO ('2020-03-01');",
            "partition \"c2\" would overlap partition \"c1\"",
        ),
        (
            "CREATE TABLE p (k uuid) PARTITION BY LIST (k);
             CREATE TABLE c1 PARTITION OF p
                 FOR VALUES IN ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11');",
            "CREATE TABLE c2 PARTITION OF p FOR VALUES IN ('{a0eebc999c0b4ef8bb6d6bb9bd380a11}');",
            "partition \"c2\" would overlap partition \"c1\"",
        ),
        // NaN sorts above Infinity.
        (
            "CREATE TABLE p (k float8) PARTITION BY RANGE (k);",
            "CREATE TABLE c1 PARTITION OF p FOR VALUES FROM ('NaN') TO ('Infinity');",
            "empty range bound specified for partition \"c1\"",
        ),
        (
            "CREATE TABLE p (k bool) PARTITION BY LIST (k);
             CREATE TABLE c1 PARTITION OF p FOR VALUES IN (true);",
            "CREATE TABLE c2 PARTITION OF p FOR VALUES IN ('yes');",
            "partition \"c2\" would overlap partition \"c1\"",
        ),
        // evaluate_expr fails on the overflow.
        (
            "CREATE TABLE p (k int8) PARTITION BY RANGE (k);",
            "CREATE TABLE c1 PARTITION OF p FOR VALUES FROM (2147483647 + 1) TO (MAXVALUE);",
            "integer out of range",
        ),
    ] {
        let err = try_apply(&[("0001.sql", setup), ("0002.sql", stmt)]).expect_err(stmt);
        assert!(err.to_string().starts_with(msg), "{stmt}\n  got: {err}");
    }
    // Another session TimeZone: a bound without a zone is not known (in
    // Tokyo the lower bound is 2019-12-31 15:00 UTC, below the upper one).
    try_apply(&[(
        "0001.sql",
        "SET TIME ZONE 'Asia/Tokyo';
         CREATE TABLE p (k timestamptz) PARTITION BY RANGE (k);
         CREATE TABLE c1 PARTITION OF p
             FOR VALUES FROM ('2020-01-01 00:00') TO ('2020-01-01 03:00+05');",
    )])
    .unwrap();
    // A label added BEFORE another sorts before it.
    let err = try_apply(&[
        ("0001.sql", "CREATE TYPE e AS ENUM ('a', 'c');"),
        ("0002.sql", "ALTER TYPE e ADD VALUE 'b' BEFORE 'c';"),
        (
            "0003.sql",
            "CREATE TABLE p (k e) PARTITION BY RANGE (k);
             CREATE TABLE c1 PARTITION OF p FOR VALUES FROM ('a') TO ('c');",
        ),
        (
            "0004.sql",
            "CREATE TABLE c2 PARTITION OF p FOR VALUES FROM ('b') TO ('c');",
        ),
    ])
    .expect_err("c2 overlaps c1");
    assert!(
        err.to_string()
            .starts_with("partition \"c2\" would overlap partition \"c1\""),
        "got: {err}"
    );
    // And these are distinct values (PG 19.0 accepts them): no rounding
    // without a typmod, two float4 values, NaN above any number.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE t (k timestamp) PARTITION BY RANGE (k);
         CREATE TABLE t1 PARTITION OF t
             FOR VALUES FROM ('2020-01-01 00:00:00.6') TO ('2020-01-01 00:00:01.4');
         CREATE TABLE f (k float4) PARTITION BY LIST (k);
         CREATE TABLE f1 PARTITION OF f FOR VALUES IN (0.1);
         CREATE TABLE f2 PARTITION OF f FOR VALUES IN (0.1000001);
         CREATE TABLE n (k numeric) PARTITION BY RANGE (k);
         CREATE TABLE n1 PARTITION OF n FOR VALUES FROM (1) TO ('NaN');",
    )]);
}

#[test]
fn rows_route_by_the_key_types_values() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE d (k date) PARTITION BY RANGE (k);
         CREATE TABLE d1 PARTITION OF d FOR VALUES FROM ('2020-01-01') TO ('2020-01-02');
         CREATE TABLE f (k float8) PARTITION BY RANGE (k);
         CREATE TABLE f1 PARTITION OF f FOR VALUES FROM (0) TO ('Infinity');",
    )]);
    // date_in drops the time of day; -0 is 0.
    db.analyze("INSERT INTO d VALUES ('2020-01-01 23:00')")
        .expect("lands in d1");
    db.analyze("INSERT INTO f VALUES ('-0')")
        .expect("lands in f1");
    // NaN is above Infinity: no partition takes it.
    let err = db
        .analyze("INSERT INTO f VALUES ('NaN')")
        .expect_err("no partition");
    assert!(
        err.to_string()
            .starts_with("no partition of relation \"f\" found for row"),
        "got: {err}"
    );
}

#[test]
fn stored_expressions_and_columns_reject_what_ddl_cannot_hold() {
    // PG 19: BuildDescForRelation / ATExecAddColumn refuse a SETOF column
    // (42P16); transformParamRef has no hook in DDL (42P02).
    assert_ddl_rejections(&[
        (
            "",
            "CREATE TABLE e (c SETOF int);",
            "column \"c\" cannot be declared SETOF",
        ),
        (
            "CREATE TABLE e (c int);",
            "ALTER TABLE e ADD COLUMN s SETOF int;",
            "column \"s\" cannot be declared SETOF",
        ),
        (
            "",
            "CREATE TYPE c AS (x SETOF int);",
            "column \"x\" cannot be declared SETOF",
        ),
        (
            "",
            "CREATE TABLE e (c int DEFAULT $1);",
            "there is no parameter $1",
        ),
        (
            "",
            "CREATE TABLE e (c int CHECK (c > $2));",
            "there is no parameter $2",
        ),
        (
            "",
            "CREATE DOMAIN d AS int DEFAULT $1;",
            "there is no parameter $1",
        ),
        (
            "",
            "CREATE FUNCTION f(a int, b int DEFAULT $1) RETURNS int LANGUAGE sql AS 'SELECT 1';",
            "there is no parameter $1",
        ),
        (
            "CREATE TABLE e (c int);",
            "CREATE INDEX ON e ((c + $1));",
            "there is no parameter $1",
        ),
    ]);
    // ALTER COLUMN TYPE and a domain take a SETOF type name as the type.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE e (c int); ALTER TABLE e ALTER COLUMN c TYPE SETOF int;
         CREATE DOMAIN d AS SETOF int;",
    )]);
}

/// A date or interval bound is the value PostgreSQL's input function gives:
/// its signs, its units and the migration session's DateStyle.
#[test]
fn date_and_interval_bounds_are_read_as_the_server_reads_them() {
    let empty = "empty range bound specified for partition \"t1\"";
    let interval = "CREATE TABLE t (a interval) PARTITION BY RANGE (a);";
    let dmy = "SET datestyle = 'ISO, DMY'; CREATE TABLE t (a date) PARTITION BY RANGE (a);";
    let mdy = "CREATE TABLE t (a date) PARTITION BY RANGE (a);";
    let bound = |b: &str| format!("CREATE TABLE t1 PARTITION OF t FOR VALUES {b};");
    for (setup, b) in [
        (interval, "FROM ('1 day ago') TO ('0')"),
        (interval, "FROM ('1 day ago') TO ('-23 hours')"),
        (interval, "FROM ('-1 year 2 mons ago') TO ('11 mons')"),
        (dmy, "FROM ('2/3/2024') TO ('1/4/2024')"),
        (mdy, "FROM ('1/4/2024') TO ('2/3/2024')"),
    ] {
        bound_accepted(setup, &bound(b));
    }
    for (setup, b, message) in [
        (interval, "FROM ('0') TO ('1 day ago')", empty),
        (interval, "FROM ('-24 hours') TO ('1 day ago')", empty),
        (dmy, "FROM ('1/4/2024') TO ('2/3/2024')", empty),
        (mdy, "FROM ('2/3/2024') TO ('1/4/2024')", empty),
        (
            mdy,
            "FROM ('2024-02-30') TO ('2024-03-01')",
            "date/time field value out of range: \"2024-02-30\"",
        ),
        (
            interval,
            "FROM ('1 fortnight') TO ('1 year')",
            "invalid input syntax for type interval: \"1 fortnight\"",
        ),
    ] {
        bound_rejected(setup, &bound(b), message);
    }
}

/// interval_in reads a number without a unit as the last field of the
/// literal's type modifier — the cast's, the column's or the domain's.
#[test]
fn interval_bounds_are_read_under_their_fields() {
    let list = |columns: &str, first: &str| {
        format!(
            "CREATE DOMAIN years AS interval year;
             CREATE TABLE p ({columns}) PARTITION BY LIST (i);
             CREATE TABLE p1 PARTITION OF p FOR VALUES IN ({first});"
        )
    };
    let second = |b: &str| format!("CREATE TABLE p2 PARTITION OF p FOR VALUES IN ({b});");
    let overlap = "partition \"p2\" would overlap partition \"p1\"";
    let (year, minutes) = ("interval '1' year", "interval '1:02' minute to second");
    for (columns, first, other, same) in [
        ("i interval", year, "interval '0'", "interval '1 year'"),
        (
            "i interval",
            minutes,
            "interval '1 hour 2 minutes'",
            "interval '1 minute 2 seconds'",
        ),
        (
            "i interval",
            "interval '1' year to month",
            "'1 year'",
            "'1 mon'",
        ),
        ("i interval year", "'1'", "'0'", "'1 year'"),
        ("i years", "'1'", "'0'", "'1 year'"),
        ("i interval", "'1'::years", "'0'", "'1 year'"),
    ] {
        bound_accepted(&list(columns, first), &second(other));
        bound_rejected(&list(columns, first), &second(same), overlap);
    }
    let range = "CREATE TABLE t (i interval) PARTITION BY RANGE (i);";
    let bound = |b: &str| format!("CREATE TABLE t1 PARTITION OF t FOR VALUES {b};");
    bound_accepted(
        range,
        &bound("FROM (interval '1' year) TO (interval '2' year)"),
    );
    bound_accepted(
        range,
        &bound("FROM (interval '1' month) TO (interval '2' year)"),
    );
    bound_rejected(
        range,
        &bound("FROM (interval '2' year) TO (interval '1' year)"),
        "empty range bound specified for partition \"t1\"",
    );
}

/// What a migration runs is planned in its own session, whose settings are
/// known; a materialized view's query, filled there, is filled again elsewhere.
#[test]
fn what_a_migration_runs_knows_its_own_settings() {
    const THIRD: &str = "(1.0::float8 / 3)::text";
    const BYTES: &str = r"('\x61'::bytea)::text";
    let not_an_integer = r#"invalid input syntax for type integer: "0.33333"#;
    let zero = format!(r"1 / (CASE WHEN {BYTES} = '\x61' THEN 0 ELSE 1 END)");
    for (sql, message) in [
        (
            format!("CREATE TABLE made AS SELECT {zero} AS x"),
            "division by zero",
        ),
        (
            format!("CREATE MATERIALIZED VIEW made AS SELECT {zero} AS x"),
            "division by zero",
        ),
        (
            format!("INSERT INTO t VALUES ({THIRD}::int)"),
            not_an_integer,
        ),
        (format!("UPDATE t SET v = {THIRD}::int"), not_an_integer),
        (
            format!("ALTER TABLE t ADD COLUMN w int DEFAULT ({THIRD}::int)"),
            not_an_integer,
        ),
        (
            format!("CREATE TABLE p1 PARTITION OF p FOR VALUES IN ({THIRD}::int)"),
            not_an_integer,
        ),
        // What it stores but plans here, without evaluating it.
        (
            format!("CREATE INDEX ON t ((v + {THIRD}::int))"),
            not_an_integer,
        ),
        (
            format!(
                "CREATE UNIQUE INDEX ON t ((v / (1 / (CASE WHEN {THIRD} IN ('0.3333333333333333', \
                 '0.333333333333333') THEN 0 ELSE 1 END))))"
            ),
            "division by zero",
        ),
        (
            format!("CREATE INDEX ON t (v) WHERE v > {THIRD}::int"),
            not_an_integer,
        ),
        (
            format!("ALTER TABLE t ADD COLUMN w int GENERATED ALWAYS AS (v + {THIRD}::int) STORED"),
            not_an_integer,
        ),
        (
            format!("CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a + {THIRD}::int) VIRTUAL)"),
            not_an_integer,
        ),
        (
            format!("CREATE TABLE k (a int) PARTITION BY RANGE ((a + {THIRD}::int))"),
            not_an_integer,
        ),
        (
            format!("ALTER TABLE t ADD EXCLUDE USING btree ((v + {THIRD}::int) WITH =)"),
            not_an_integer,
        ),
        (
            format!("INSERT INTO short VALUES ({THIRD})"),
            "value too long for type character varying(3)",
        ),
        (
            format!(
                "CREATE TABLE q1 PARTITION OF q FOR VALUES IN ({THIRD});
                 CREATE TABLE q2 PARTITION OF q
                     FOR VALUES IN ('0.3333333333333333', '0.333333333333333')"
            ),
            r#"partition "q2" would overlap partition "q1""#,
        ),
    ] {
        for set in ["", "SET extra_float_digits = 0;"] {
            let schema = format!(
                "{set} CREATE TABLE t (v int); INSERT INTO t VALUES (1);
                 CREATE TABLE short (v varchar(3));
                 CREATE TABLE p (a int) PARTITION BY LIST (a);
                 CREATE TABLE q (a text) PARTITION BY LIST (a);"
            );
            let err = try_apply(&[("0001.sql", &schema), ("0002.sql", &sql)])
                .expect_err(&sql)
                .to_string();
            assert!(err.contains(message), "{set} {sql}\n  got: {err}");
        }
    }
    // The planner of whoever reads or refreshes them decides.
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(&format!(
        "CREATE VIEW v AS SELECT CASE WHEN {THIRD} = '0.3333333333333333' THEN 1 END AS x;
         CREATE MATERIALIZED VIEW m AS
             SELECT CASE WHEN {THIRD} = '0.3333333333333333' THEN 1 END AS x;"
    ))
    .unwrap();
    for relation in ["v", "m"] {
        let query = db.analyze(&format!("SELECT x FROM {relation}")).unwrap();
        assert!(query.columns[0].nullable, "{relation}");
    }
}

/// A text `interval_in` reads only under the column's fields.
#[test]
fn a_literal_only_a_columns_fields_allow_is_a_bound_and_a_default() {
    let invalid = "invalid input syntax for type interval: \"1 2\"";
    let list = "CREATE TABLE p (i interval hour) PARTITION BY LIST (i);";
    let bound = |b: &str| format!("CREATE TABLE p1 PARTITION OF p FOR VALUES {b};");
    bound_accepted(list, &bound("IN ('1 2')"));
    bound_accepted(
        "CREATE TABLE p (i interval day to hour) PARTITION BY RANGE (i);",
        &bound("FROM ('1 2') TO ('1 3')"),
    );
    bound_rejected(
        "CREATE TABLE p (i interval) PARTITION BY LIST (i);",
        &bound("IN ('1 2')"),
        invalid,
    );
    let table = "CREATE TABLE c (i interval hour DEFAULT '1 2', j interval day to hour);";
    for accepted in [
        "ALTER TABLE c ALTER COLUMN j SET DEFAULT '1 2';",
        "ALTER TABLE c ADD COLUMN k interval hour DEFAULT '1 2';",
        "CREATE DOMAIN d AS interval hour DEFAULT '1 2';",
        "CREATE DOMAIN d AS interval hour; ALTER DOMAIN d SET DEFAULT '1 2';",
    ] {
        bound_accepted(table, accepted);
    }
    for rejected in [
        "CREATE TABLE e (i interval DEFAULT '1 2');",
        "ALTER TABLE c ADD CHECK (i > '1 2');",
        "CREATE DOMAIN d AS interval DEFAULT '1 2';",
    ] {
        bound_rejected(table, rejected, invalid);
    }
}
