//! CREATE VIEW: column resolution at creation time, `*` expansion,
//! dependency tracking (columns in SELECT, WHERE, JOIN ON, ORDER BY),
//! CASCADE semantics, view invalidation on column type change,
//! view AST rewrite on table/column rename.

use crate::common::*;

// ── PostgreSQL-compatible column resolution at CREATE time ─────────────────

#[test]
fn view_basic_columns_resolved_at_creation() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
         CREATE VIEW v AS SELECT id, name FROM t;",
    )]);

    let view = snap.resolve_table(None, "v").unwrap();
    assert_eq!(view.relkind, RelKind::View);
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(attrs.len(), 2);
    assert_eq!(attrs[0].attname, "id");
    assert_eq!(attrs[1].attname, "name");
}

#[test]
fn view_star_expanded_at_creation_time() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT * FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t ADD COLUMN age INT;"),
    ]);

    let view = snap.resolve_table(None, "v").unwrap();
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(
        attrs.len(),
        2,
        "SELECT * should be expanded at creation time"
    );
    assert_eq!(attrs[0].attname, "id");
    assert_eq!(attrs[1].attname, "name");

    let table = snap.resolve_table(None, "t").unwrap();
    assert_eq!(snap.attributes_of(table.oid).len(), 3);
}

#[test]
fn view_add_unrelated_column_succeeds() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT id FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t ADD COLUMN age INT;"),
    ]);

    let view = snap.resolve_table(None, "v").unwrap();
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(attrs.len(), 1);
    assert_eq!(attrs[0].attname, "id");
}

#[test]
fn view_with_join() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE users (id INT NOT NULL, name TEXT NOT NULL);
         CREATE TABLE posts (id INT NOT NULL, user_id INT NOT NULL, title TEXT NOT NULL);
         CREATE VIEW user_posts AS
             SELECT u.name, p.title FROM users u JOIN posts p ON p.user_id = u.id;",
    )]);

    let view = snap.resolve_table(None, "user_posts").unwrap();
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(attrs.len(), 2);
    assert_eq!(attrs[0].attname, "name");
    assert_eq!(attrs[1].attname, "title");
}

#[test]
fn view_with_aliases() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
         CREATE VIEW v (the_id, the_name) AS SELECT id, name FROM t;",
    )]);

    let view = snap.resolve_table(None, "v").unwrap();
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(attrs[0].attname, "the_id");
    assert_eq!(attrs[1].attname, "the_name");
}

// ── DROP COLUMN with view dependency ───────────────────────────────────────

#[test]
fn view_drop_referenced_column_fails_without_cascade() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN name;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop column name of table t because other objects depend on it (view v depends on column name of table t)"
    );
}

#[test]
fn view_drop_referenced_column_cascade_drops_view() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN name CASCADE;"),
    ]);

    assert!(
        snap.resolve_table(None, "v").is_none(),
        "view should be dropped by CASCADE"
    );
    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    assert_eq!(attrs.len(), 1);
    assert_eq!(attrs[0].attname, "id");
}

#[test]
fn view_drop_unrelated_column_succeeds() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL, age INT);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN age;"),
    ]);

    let view = snap.resolve_table(None, "v").unwrap();
    assert_eq!(snap.attributes_of(view.oid).len(), 2);
}

// ── ALTER COLUMN TYPE with view dependency ─────────────────────────────────

#[test]
fn view_alter_type_fails_without_cascade() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, amount INT);
             CREATE VIEW v AS SELECT id, amount FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t ALTER COLUMN amount TYPE BIGINT;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot alter type of a column used by a view or rule: column t.amount is referenced by view(s) public.v (hint: drop the view(s) first, alter the column, then recreate)",
    );
}

#[test]
fn view_alter_type_drop_view_then_alter_then_recreate() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, amount INT);
             CREATE VIEW v AS SELECT id, amount FROM t;",
        ),
        (
            "0002.sql",
            "DROP VIEW v;
             ALTER TABLE t ALTER COLUMN amount TYPE BIGINT;
             CREATE VIEW v AS SELECT id, amount FROM t;",
        ),
    ]);

    let view = snap.resolve_table(None, "v").unwrap();
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(attrs.len(), 2);
    let amount = attrs.iter().find(|c| c.attname == "amount").unwrap();
    let int8_oid = snap
        .resolve_type_by_name(Some("pg_catalog"), "int8")
        .unwrap()
        .oid;
    assert_eq!(amount.atttypid, int8_oid);
}

#[test]
fn view_alter_unrelated_column_succeeds() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT, age INT);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t ALTER COLUMN age TYPE BIGINT;"),
    ]);

    let view = snap.resolve_table(None, "v").unwrap();
    assert_eq!(snap.attributes_of(view.oid).len(), 2);
}

// ── DROP TABLE with view dependency ────────────────────────────────────────

#[test]
fn view_drop_table_fails_without_cascade() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL);
             CREATE VIEW v AS SELECT id FROM t;",
        ),
        ("0002.sql", "DROP TABLE t;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop table t because other objects depend on it (view v depends on table t)"
    );
}

#[test]
fn view_drop_table_cascade_drops_view() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL);
             CREATE VIEW v AS SELECT id FROM t;",
        ),
        ("0002.sql", "DROP TABLE t CASCADE;"),
    ]);

    assert!(snap.resolve_table(None, "t").is_none());
    assert!(snap.resolve_table(None, "v").is_none());
}

// ── Structured dependency tracking ─────────────────────────────────────────

#[test]
fn view_with_invalid_column_fails_migration() {
    let result = try_apply(&[(
        "0001.sql",
        "CREATE TABLE users (id INT NOT NULL);
         CREATE VIEW bad AS SELECT nao_existe FROM users;",
    )]);

    assert_ddl_err!(
        result,
        DdlError::ViewAnalysis { .. },
        "column \"nao_existe\" does not exist (while analyzing view 'public.bad')"
    );
}

#[test]
fn view_deps_only_track_referenced_columns() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE users (id INT NOT NULL, name TEXT NOT NULL);
         CREATE TABLE orders (id INT NOT NULL, user_id INT NOT NULL);
         CREATE VIEW v AS
             SELECT u.id FROM users u JOIN orders o ON o.user_id = u.id;",
    )]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);

    let users = QualifiedName::new("public", "users");
    let orders = QualifiedName::new("public", "orders");

    assert!(table_deps.contains(&users));
    assert!(table_deps.contains(&orders));

    assert!(
        col_deps.iter().any(|(k, c)| k == &users && c == "id"),
        "users.id must be tracked: {col_deps:?}",
    );
    assert!(
        col_deps.iter().any(|(k, c)| k == &orders && c == "user_id"),
        "orders.user_id must be tracked: {col_deps:?}",
    );
    assert!(
        !col_deps.iter().any(|(k, c)| k == &orders && c == "id"),
        "orders.id must NOT be tracked: {col_deps:?}",
    );
}

#[test]
fn view_deps_track_schema_qualified_columns() {
    let snap = build(&[(
        "0001.sql",
        "CREATE SCHEMA app;
         CREATE TABLE app.users (id INT NOT NULL, name TEXT NOT NULL);
         CREATE VIEW v AS SELECT app.users.id FROM app.users;",
    )]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);
    let users = QualifiedName::new("app", "users");

    assert!(table_deps.contains(&users));
    assert!(
        col_deps.iter().any(|(k, c)| k == &users && c == "id"),
        "schema-qualified column ref must resolve to (app.users, id): {col_deps:?}",
    );
}

#[test]
fn view_deps_dedup_on_self_join() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL, parent_id INT);
         CREATE VIEW v AS
             SELECT a.id, b.id AS parent_id
             FROM t a JOIN t b ON b.id = a.parent_id;",
    )]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);
    let t = QualifiedName::new("public", "t");

    let t_count = table_deps.iter().filter(|k| *k == &t).count();
    assert_eq!(
        t_count, 1,
        "self-joined table must be dedup'd: {table_deps:?}"
    );

    let id_count = col_deps
        .iter()
        .filter(|(k, c)| k == &t && c == "id")
        .count();
    let parent_count = col_deps
        .iter()
        .filter(|(k, c)| k == &t && c == "parent_id")
        .count();
    assert_eq!(id_count, 1);
    assert_eq!(parent_count, 1);
}

#[test]
fn view_with_cte_does_not_treat_cte_as_table_dep() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE users (id INT NOT NULL, name TEXT NOT NULL);
         CREATE VIEW v AS
             WITH u AS (SELECT id, name FROM users)
             SELECT id, name FROM u;",
    )]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);

    let users = QualifiedName::new("public", "users");
    assert!(table_deps.contains(&users));
    assert_eq!(table_deps.len(), 1);
    assert!(
        col_deps.iter().all(|(k, _)| k == &users),
        "no CTE-qualified entries should appear: {col_deps:?}",
    );
}

// ── RENAME / SET SCHEMA propagation into view deps ─────────────────────────

#[test]
fn view_deps_updated_after_rename_table() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t RENAME TO t2;"),
    ]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);
    let new = QualifiedName::new("public", "t2");

    // Dep references are by OID — rename doesn't change OIDs, but the
    // resolved name follows the new relname.
    assert!(table_deps.contains(&new));
    assert!(col_deps.iter().any(|(k, c)| k == &new && c == "id"));
    assert!(col_deps.iter().any(|(k, c)| k == &new && c == "name"));
}

#[test]
fn view_deps_updated_after_rename_column() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t RENAME COLUMN name TO full_name;"),
    ]);

    let view_oid = class_oid(&snap, None, "v");
    let col_deps = view_column_deps(&snap, view_oid);
    let t = QualifiedName::new("public", "t");

    assert!(
        col_deps.iter().any(|(k, c)| k == &t && c == "full_name"),
        "renamed column must appear in deps: {col_deps:?}",
    );
    assert!(
        col_deps.iter().all(|(_, c)| c != "name"),
        "old column name must be gone from deps: {col_deps:?}",
    );
}

#[test]
fn view_deps_updated_after_set_schema() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE SCHEMA app;
             CREATE TABLE t (id INT NOT NULL);
             CREATE VIEW v AS SELECT id FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t SET SCHEMA app;"),
    ]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);
    let new = QualifiedName::new("app", "t");

    assert!(table_deps.contains(&new));
    assert!(col_deps.iter().any(|(k, c)| k == &new && c == "id"));
}

#[test]
fn view_deps_updated_after_rename_schema() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE SCHEMA app;
             CREATE TABLE app.users (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW app.v AS SELECT id, name FROM app.users;",
        ),
        ("0002.sql", "ALTER SCHEMA app RENAME TO core;"),
    ]);

    let view_oid = class_oid(&snap, Some("core"), "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);
    let new = QualifiedName::new("core", "users");

    assert!(table_deps.contains(&new));
    assert!(col_deps.iter().any(|(k, _)| k == &new));
    assert!(col_deps.iter().all(|(k, _)| k.schema != "app"));
}

#[test]
fn view_deps_unchanged_on_unrelated_rename() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL);
             CREATE TABLE other (id INT NOT NULL);
             CREATE VIEW v AS SELECT id FROM t;",
        ),
        ("0002.sql", "ALTER TABLE other RENAME TO other2;"),
    ]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let col_deps = view_column_deps(&snap, view_oid);
    let t = QualifiedName::new("public", "t");

    assert_eq!(table_deps, vec![t.clone()]);
    assert!(col_deps.iter().all(|(k, c)| k == &t && c == "id"));
}

#[test]
fn view_deps_rename_column_unrelated_is_noop() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL, age INT);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t RENAME COLUMN age TO years;"),
    ]);

    let view_oid = class_oid(&snap, None, "v");
    let col_deps = view_column_deps(&snap, view_oid);
    let t = QualifiedName::new("public", "t");

    let names: Vec<&str> = col_deps
        .iter()
        .filter(|(k, _)| k == &t)
        .map(|(_, c)| c.as_str())
        .collect();
    assert!(names.contains(&"id"));
    assert!(names.contains(&"name"));
    assert!(!names.contains(&"age"));
    assert!(!names.contains(&"years"));
}

#[test]
fn view_deps_rename_preserves_self_join_dedup() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, parent_id INT);
             CREATE VIEW v AS
                 SELECT a.id, b.id AS parent_id
                 FROM t a JOIN t b ON b.id = a.parent_id;",
        ),
        ("0002.sql", "ALTER TABLE t RENAME TO nodes;"),
    ]);

    let view_oid = class_oid(&snap, None, "v");
    let table_deps = view_table_deps(&snap, view_oid);
    let nodes = QualifiedName::new("public", "nodes");

    let count = table_deps.iter().filter(|k| *k == &nodes).count();
    assert_eq!(
        count, 1,
        "self-join dedup must survive rename: {table_deps:?}"
    );
    assert!(!table_deps.iter().any(|k| k.name == "t"));
}

// ── Stored AST + serde roundtrip ───────────────────────────────────────────

#[test]
fn view_def_stores_resolved_ast() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL);
         CREATE VIEW v AS SELECT id FROM t;",
    )]);

    let view = snap.resolve_table(None, "v").unwrap();
    assert!(
        snap.view_body(view.oid).is_some(),
        "pg_rewrite._RETURN should be populated for freshly-created views",
    );
}

#[test]
fn drop_view_removes_pg_rewrite_return_rule() {
    // PG: dropping a view tears its `_RETURN` rule down with it.
    let mut db = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL);
         CREATE VIEW v AS SELECT id FROM t;",
    )]);

    let view_oid = db.resolve_table(None, "v").unwrap().oid;
    assert!(db.view_body(view_oid).is_some());

    db.apply_sql("DROP VIEW v;").unwrap();
    assert!(db.view_body(view_oid).is_none());
}

#[test]
fn create_or_replace_view_replaces_pg_rewrite_body() {
    // CREATE OR REPLACE drops the old pg_class + pg_rewrite rows and emits
    // fresh ones. The new body must round-trip the new column shape.
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, slug TEXT NOT NULL);
             CREATE VIEW v AS SELECT id FROM t;",
        ),
        (
            "0002.sql",
            "CREATE OR REPLACE VIEW v AS SELECT id, slug FROM t;",
        ),
    ]);

    let view = snap.resolve_table(None, "v").unwrap();
    let body = snap.view_body(view.oid).expect("rule must exist");
    // The rebuilt body must end up referencing both attnums (1 = id,
    // 2 = slug). Cheapest cross-check: attribute count.
    assert_eq!(snap.attributes_of(view.oid).len(), 2);
    assert!(body.ast.is_some());
}

#[test]
fn matview_also_stores_select_in_pg_rewrite() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL);
         CREATE MATERIALIZED VIEW mv AS SELECT id FROM t;",
    )]);

    let mv = snap.resolve_table(None, "mv").unwrap();
    assert!(matches!(mv.relkind, RelKind::MaterializedView));
    assert!(
        snap.view_body(mv.oid).is_some(),
        "matviews keep their SELECT in pg_rewrite._RETURN, same as views",
    );
}

#[test]
fn view_def_serde_roundtrip_preserves_ast() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE t (id INT NOT NULL, name TEXT);
         CREATE VIEW v AS SELECT id, name FROM t;",
    )]);

    let json = serde_json::to_string(&snap.to_seed()).unwrap();
    let back: PgCatalog = PgCatalog::from_seed(serde_json::from_str(&json).unwrap());

    let original = snap.resolve_table(None, "v").unwrap();
    let restored = back.resolve_table(None, "v").unwrap();
    assert_eq!(snap.view_body(original.oid), back.view_body(restored.oid));

    let original_table_deps = view_table_deps(&snap, original.oid);
    let restored_table_deps = view_table_deps(&back, restored.oid);
    assert_eq!(original_table_deps, restored_table_deps);

    let original_col_deps = view_column_deps(&snap, original.oid);
    let restored_col_deps = view_column_deps(&back, restored.oid);
    assert_eq!(original_col_deps, restored_col_deps);
}

// ── CREATE OR REPLACE VIEW ─────────────────────────────────────────────────

#[test]
fn create_or_replace_view() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL, age INT);
             CREATE VIEW v AS SELECT id, name FROM t;",
        ),
        (
            "0002.sql",
            "CREATE OR REPLACE VIEW v AS SELECT id, name, age FROM t;",
        ),
    ]);

    let view = snap.resolve_table(None, "v").unwrap();
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(attrs.len(), 3);
    assert_eq!(attrs[2].attname, "age");
}

// ── CREATE / DROP MATERIALIZED VIEW ────────────────────────────────────────

#[test]
fn create_materialized_view_is_registered() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL);
         CREATE MATERIALIZED VIEW item_names AS SELECT id, name FROM items;",
    )]);

    let view = snap
        .resolve_table(None, "item_names")
        .expect("materialized view should be registered as a relation");
    assert_eq!(view.relkind, RelKind::MaterializedView);
    let attrs = snap.attributes_of(view.oid);
    assert_eq!(attrs.len(), 2);
    assert_eq!(attrs[0].attname, "id");
    assert_eq!(attrs[1].attname, "name");
}

#[test]
fn drop_materialized_view_removes_it() {
    let snap = build(&[(
        "0001.sql",
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL);
         CREATE MATERIALIZED VIEW item_names AS SELECT id, name FROM items;
         DROP MATERIALIZED VIEW item_names;",
    )]);

    assert!(snap.resolve_table(None, "item_names").is_none());
}

// ── Column-level view dependencies (expression / WHERE / JOIN / ORDER BY) ──

#[test]
fn drop_column_referenced_by_view_expression_fails() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT id + 1 AS next_id FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN id;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop column id of table t because other objects depend on it (view v depends on column id of table t)"
    );
}

#[test]
fn drop_column_referenced_in_view_where_fails() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT name FROM t WHERE id > 10;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN id;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop column id of table t because other objects depend on it (view v depends on column id of table t)"
    );
}

#[test]
fn drop_column_referenced_in_view_join_on_fails() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t1 (id INT NOT NULL, name TEXT NOT NULL);
             CREATE TABLE t2 (id INT NOT NULL, status TEXT NOT NULL);
             CREATE VIEW v AS SELECT t1.name FROM t1 JOIN t2 ON t1.id = t2.id;",
        ),
        ("0002.sql", "ALTER TABLE t2 DROP COLUMN id;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop column id of table t2 because other objects depend on it (view v depends on column id of table t2)"
    );
}

#[test]
fn drop_column_referenced_in_view_order_by_fails() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL, score INT);
             CREATE VIEW v AS SELECT name FROM t ORDER BY score;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN score;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop column score of table t because other objects depend on it (view v depends on column score of table t)"
    );
}

#[test]
fn drop_column_aliased_by_view_fails() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE VIEW v AS SELECT id, name AS n FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN name;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop column name of table t because other objects depend on it (view v depends on column name of table t)"
    );
}

#[test]
fn drop_column_not_referenced_by_view_despite_name_match_succeeds() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL, age INT);
             CREATE VIEW v AS SELECT count(*) AS age FROM t;",
        ),
        ("0002.sql", "ALTER TABLE t DROP COLUMN age;"),
    ]);

    let table = snap.resolve_table(None, "t").unwrap();
    let attrs = snap.attributes_of(table.oid);
    assert!(attrs.iter().all(|c| c.attname != "age"));
    assert!(snap.resolve_table(None, "v").is_some());
}

// ── View-on-view CASCADE chain ────────────────────────────────────────────

#[test]
fn drop_view_fails_when_another_view_depends_on_it() {
    let result = try_apply(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL);
             CREATE VIEW v1 AS SELECT id FROM t;
             CREATE VIEW v2 AS SELECT id FROM v1;",
        ),
        ("0002.sql", "DROP VIEW v1;"),
    ]);

    assert_ddl_err!(
        result,
        DdlError::DependencyError(_),
        "cannot drop view v1 because other objects depend on it (view v2 depends on view v1)"
    );
}

#[test]
fn drop_view_cascade_removes_dependent_views() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL);
             CREATE VIEW v1 AS SELECT id FROM t;
             CREATE VIEW v2 AS SELECT id FROM v1;",
        ),
        ("0002.sql", "DROP VIEW v1 CASCADE;"),
    ]);

    assert!(snap.resolve_table(None, "v1").is_none());
    assert!(snap.resolve_table(None, "v2").is_none());
    assert!(snap.resolve_table(None, "t").is_some());
}

// ── Function/type bindings flow through pg_depend ───────────────────────────
//
// Views that name a function (`lower(x)`) or a type (`x::my_domain`) record
// pg_depend rows so DROP FUNCTION / DROP TYPE without CASCADE fails. Mirrors
// PG: every name slot in a view's query becomes a dep.

#[test]
fn drop_function_referenced_by_view_fails_without_cascade() {
    // PG: `cannot drop function ... because other objects depend on it`
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
                 CREATE FUNCTION shout(s TEXT) RETURNS TEXT \
                   LANGUAGE SQL IMMUTABLE AS $$ SELECT upper(s) $$;
                 CREATE VIEW v AS SELECT id, shout(name) AS yelled FROM t;",
            ),
            ("0002.sql", "DROP FUNCTION shout(text);"),
        ]),
        DdlError::DependencyError(_),
        "cannot drop function shout(text) because other objects depend on it (view v depends on function shout(text))",
    );
}

#[test]
fn drop_function_cascade_removes_dependent_view() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE TABLE t (id INT NOT NULL, name TEXT NOT NULL);
             CREATE FUNCTION shout(s TEXT) RETURNS TEXT \
               LANGUAGE SQL IMMUTABLE AS $$ SELECT upper(s) $$;
             CREATE VIEW v AS SELECT id, shout(name) AS yelled FROM t;",
        ),
        ("0002.sql", "DROP FUNCTION shout(text) CASCADE;"),
    ]);

    assert!(snap.resolve_table(None, "v").is_none());
    assert!(snap.resolve_table(None, "t").is_some());
}

#[test]
fn drop_aggregate_referenced_by_view_fails_without_cascade() {
    // Aggregates share pg_proc + the same function-binding edge, so the
    // same protection must apply.
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE t (id INT NOT NULL, score INT NOT NULL);
                 CREATE AGGREGATE custom_sum(int) (sfunc = int4pl, stype = int);
                 CREATE VIEW v AS SELECT custom_sum(score) AS total FROM t;",
            ),
            ("0002.sql", "DROP AGGREGATE custom_sum(int);"),
        ]),
        DdlError::DependencyError(_),
        "cannot drop function custom_sum(integer) because other objects depend on it (view v depends on function custom_sum(integer))",
    );
}

#[test]
fn drop_type_referenced_by_view_cast_fails_without_cascade() {
    // PG: a view that casts to a domain registers a pg_depend row to the
    // domain — DROP DOMAIN without CASCADE has to surface that.
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE DOMAIN positive_int AS INT CHECK (VALUE > 0);
                 CREATE TABLE t (id INT NOT NULL);
                 CREATE VIEW v AS SELECT id::positive_int AS pos FROM t;",
            ),
            ("0002.sql", "DROP DOMAIN positive_int;"),
        ]),
        DdlError::DependencyError(_),
        "cannot drop type positive_int because other objects depend on it (view v depends on type positive_int)",
    );
}

#[test]
fn drop_type_cascade_removes_dependent_view() {
    let snap = build(&[
        (
            "0001.sql",
            "CREATE DOMAIN positive_int AS INT CHECK (VALUE > 0);
             CREATE TABLE t (id INT NOT NULL);
             CREATE VIEW v AS SELECT id::positive_int AS pos FROM t;",
        ),
        ("0002.sql", "DROP DOMAIN positive_int CASCADE;"),
    ]);

    assert!(snap.resolve_table(None, "v").is_none());
    assert!(snap.resolve_table(None, "t").is_some());
}

#[test]
fn drop_function_unused_by_view_succeeds() {
    // Sanity: dropping a function that no view depends on must still go
    // through. The new pg_depend edges only block when a view references
    // the callee.
    let snap = build(&[
        (
            "0001.sql",
            "CREATE FUNCTION shout(s TEXT) RETURNS TEXT \
               LANGUAGE SQL IMMUTABLE AS $$ SELECT upper(s) $$;",
        ),
        ("0002.sql", "DROP FUNCTION shout(text);"),
    ]);
    assert!(snap.find_functions(None, "shout").is_empty());
}

// ── Name collisions (heap_create_with_catalog / DefineVirtualRelation) ──────

#[test]
fn create_view_over_an_existing_table_is_rejected() {
    // PG 18: 42P07 relation "t" already exists.
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (a int); CREATE VIEW t AS SELECT 'x'::text AS b;",
        )]),
        DdlError::DuplicateObject(_),
        "relation \"t\" already exists",
    );
}

#[test]
fn create_or_replace_view_requires_an_existing_view() {
    // PG 18: 42809 "v" is not a view (a table, a matview).
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE v (a int); CREATE OR REPLACE VIEW v AS SELECT 'x'::text AS b;",
        )]),
        DdlError::DuplicateObject(_),
        "\"v\" is not a view",
    );
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE MATERIALIZED VIEW mvv AS SELECT 1 AS a;
             CREATE OR REPLACE VIEW mvv AS SELECT 1 AS a;",
        )]),
        DdlError::DuplicateObject(_),
        "\"mvv\" is not a view",
    );
}

#[test]
fn relation_names_collide_with_type_names() {
    // PG 18: 42710 type "e" already exists — for tables, views, matviews,
    // CTAS and sequences alike.
    for stmt in [
        "CREATE TABLE e (a int);",
        "CREATE VIEW e AS SELECT 1 AS x;",
        "CREATE TABLE e AS SELECT 1 AS x;",
        "CREATE MATERIALIZED VIEW e AS SELECT 1 AS x;",
        "CREATE SEQUENCE e;",
    ] {
        assert_ddl_err!(
            try_apply(&[
                ("0001.sql", "CREATE TYPE e AS ENUM ('a');"),
                ("0002.sql", stmt)
            ]),
            DdlError::DuplicateObject(_),
            "type \"e\" already exists",
        );
    }
}

#[test]
fn create_or_replace_view_keeps_existing_columns() {
    // PG 18 checkViewColumns: 42P16 for dropping, renaming or retyping.
    let base = "CREATE TABLE t (a int, b text); CREATE VIEW v AS SELECT a, b FROM t;";
    assert_ddl_err!(
        try_apply(&[
            ("0001.sql", base),
            ("0002.sql", "CREATE OR REPLACE VIEW v AS SELECT a FROM t;"),
        ]),
        DdlError::Parse(_),
        "cannot drop columns from view",
    );
    assert_ddl_err!(
        try_apply(&[
            ("0001.sql", base),
            (
                "0002.sql",
                "CREATE OR REPLACE VIEW v AS SELECT b AS a, b FROM t;"
            ),
        ]),
        DdlError::Parse(_),
        "cannot change data type of view column \"a\" from integer to text",
    );
    assert_ddl_err!(
        try_apply(&[
            ("0001.sql", base),
            (
                "0002.sql",
                "CREATE OR REPLACE VIEW v AS SELECT a AS z, b FROM t;"
            ),
        ]),
        DdlError::Parse(_),
        "cannot change name of view column \"a\" to \"z\"",
    );
    assert_ddl_err!(
        try_apply(&[
            (
                "0001.sql",
                "CREATE TABLE t (a varchar(5)); CREATE VIEW vt AS SELECT a FROM t;",
            ),
            (
                "0002.sql",
                "CREATE OR REPLACE VIEW vt AS SELECT a::varchar(6) AS a FROM t;",
            ),
        ]),
        DdlError::Parse(_),
        "cannot change data type of view column \"a\" from character varying(5) to character varying(6)",
    );
}

#[test]
fn create_or_replace_view_may_append_columns_and_keeps_dependents() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int, b text);
         CREATE VIEW v AS SELECT a FROM t;
         CREATE VIEW w AS SELECT a FROM v;
         CREATE OR REPLACE VIEW v AS SELECT a, b FROM t;",
    )]);
    assert_cols(
        &db.analyze("SELECT * FROM v").unwrap(),
        vec![cn("a", int4()), cn("b", text())],
    );
    // `w` still depends on `v`: dropping `v` without CASCADE is refused.
    let mut db = db;
    assert!(db.apply_sql("DROP VIEW v;").is_err());
}

#[test]
fn create_view_column_name_checks() {
    // PG 18: 42601 more column names than columns; 42701 duplicate name.
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE VIEW v2 (x, y) AS SELECT 1 AS a;")]),
        DdlError::Parse(_),
        "CREATE VIEW specifies more column names than columns",
    );
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE VIEW v9 AS SELECT 1 AS a, 2 AS a;")]),
        DdlError::DuplicateObject(_),
        "column \"a\" specified more than once",
    );
}

// ── CREATE TABLE AS / SELECT INTO ───────────────────────────────────────────

#[test]
fn create_table_as_columns_are_nullable() {
    // PG 18: CTAS columns have attnotnull = f, so NULL can be inserted.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int NOT NULL); CREATE TABLE t2 AS SELECT a FROM t;",
    )]);
    assert_cols(
        &db.analyze("SELECT * FROM t2").unwrap(),
        vec![cn("a", int4())],
    );
    db.analyze("INSERT INTO t2 VALUES (NULL)").unwrap();
}

#[test]
fn create_table_as_applies_the_column_name_list() {
    // PG 18 `\d t3`: x integer, y text; `\d t6`: x integer, b integer.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int NOT NULL);
         CREATE TABLE t3 (x, y) AS SELECT a, a::text FROM t;
         CREATE TABLE t6 (x) AS SELECT a, a AS b FROM t;
         CREATE MATERIALIZED VIEW mv2 (q) AS SELECT 1 AS a;",
    )]);
    assert_cols(
        &db.analyze("SELECT * FROM t3").unwrap(),
        vec![cn("x", int4()), cn("y", text())],
    );
    assert_cols(
        &db.analyze("SELECT * FROM t6").unwrap(),
        vec![cn("x", int4()), cn("b", int4())],
    );
    assert_eq!(
        db.analyze("SELECT * FROM mv2").unwrap().columns[0].name,
        "q"
    );
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t (a int); CREATE TABLE t5 (x, y, z) AS SELECT a, a FROM t;",
        )]),
        DdlError::Parse(_),
        "too many column names were specified",
    );
    assert_ddl_err!(
        try_apply(&[("0001.sql", "CREATE TABLE t8 AS SELECT 1 AS a, 2 AS a;")]),
        DdlError::DuplicateObject(_),
        "column \"a\" specified more than once",
    );
}

#[test]
fn create_table_as_if_not_exists_keeps_the_existing_relation() {
    // PG 18: NOTICE relation "t4" already exists, skipping — t4 keeps `a`.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t4 AS SELECT 1 AS a;
         CREATE TABLE IF NOT EXISTS t4 AS SELECT 'x' AS b;
         CREATE MATERIALIZED VIEW mv AS SELECT 1 AS a;
         CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT 'x' AS b;",
    )]);
    assert_cols(
        &db.analyze("SELECT * FROM t4").unwrap(),
        vec![cn("a", int4())],
    );
    assert_eq!(db.analyze("SELECT * FROM mv").unwrap().columns[0].name, "a");
    assert_ddl_err!(
        try_apply(&[(
            "0001.sql",
            "CREATE TABLE t4 AS SELECT 1 AS a; CREATE TABLE t4 AS SELECT 1 AS a;",
        )]),
        DdlError::DuplicateObject(_),
        "relation \"t4\" already exists",
    );
}

#[test]
fn select_into_creates_a_table() {
    // PG 18 `\d t7`: a integer (nullable).
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int NOT NULL); SELECT a INTO t7 FROM t;",
    )]);
    assert_cols(
        &db.analyze("SELECT * FROM t7").unwrap(),
        vec![cn("a", int4())],
    );
}

// ── `rel.*` in the VALUES of a rule action or a SQL function body ──────────

#[test]
fn rule_action_values_expand_new_star() {
    // transformInsertStmt expands each VALUES row with
    // transformExpressionList: `new.*` is one value per column of the rule's
    // table, the same as in a SELECT list.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE tt (f1 int, data text);
         CREATE TABLE tt_log (f1 int, data text);
         CREATE RULE insert_tt_rule AS ON INSERT TO tt DO ALSO INSERT INTO tt_log VALUES (new.*);
         CREATE TABLE tt_log2 (f1 int, data text, at int);
         CREATE RULE insert_tt_rule2 AS ON INSERT TO tt DO ALSO
             INSERT INTO tt_log2 VALUES (new.*, 1), (new.*, 2);
         CREATE RULE update_tt_rule AS ON UPDATE TO tt DO ALSO
             INSERT INTO tt_log2 (data, f1) VALUES ((new).data, (old).f1);",
    )]);
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE tt (f1 int, data text);
         CREATE TABLE tt_log (f1 int);
         CREATE RULE r AS ON INSERT TO tt DO ALSO INSERT INTO tt_log VALUES (new.*);",
    )])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("INSERT has more expressions than target columns"),
        "{err}"
    );
}

#[test]
fn sql_function_values_expand_a_composite_parameter() {
    // A parameter's `v.*` is a field selection per field (ExpandIndirectionStar
    // after the parameter hook resolved `v`), in VALUES as anywhere else.
    build_db(&[(
        "0001.sql",
        "CREATE TABLE compos (f1 int, f2 text);
         CREATE FUNCTION fcompos1(v compos) RETURNS void
             AS $$ insert into compos values (v.*); $$ LANGUAGE sql;
         CREATE FUNCTION fcompos2(v compos) RETURNS void
             AS $$ insert into compos values ((v).*); $$ LANGUAGE sql;
         CREATE FUNCTION fcompos3(v compos) RETURNS void
             AS $$ insert into compos select v.*; $$ LANGUAGE sql;
         CREATE FUNCTION fcompos4(v compos) RETURNS void
             AS $$ insert into compos values (fcompos4.v.*); $$ LANGUAGE sql;
         CREATE FUNCTION fcompos5(v compos) RETURNS SETOF compos
             AS $$ select v.* $$ LANGUAGE sql;",
    )]);
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE compos (f1 int, f2 text);
         CREATE FUNCTION f(v compos) RETURNS void
             AS $$ insert into compos values (v.*, 1); $$ LANGUAGE sql;",
    )])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("INSERT has more expressions than target columns"),
        "{err}"
    );
    // A scalar parameter has no fields to expand.
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE compos (f1 int, f2 text);
         CREATE FUNCTION f(v int) RETURNS void
             AS $$ insert into compos values (v.*); $$ LANGUAGE sql;",
    )])
    .unwrap_err();
    assert!(
        err.to_string().starts_with("type integer is not composite"),
        "{err}"
    );
}

// ── View nullability follows the base tables (PG re-expands views) ──────────

#[test]
fn view_nullability_follows_drop_not_null() {
    // PG 18: after DROP NOT NULL the view returns rows where b IS NULL.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int NOT NULL, b int NOT NULL);
         CREATE VIEW v AS SELECT a, b FROM t;
         CREATE VIEW vs AS SELECT * FROM t;
         CREATE VIEW vv AS SELECT b FROM v;
         CREATE MATERIALIZED VIEW mv AS SELECT a, b FROM t;
         ALTER TABLE t ALTER COLUMN b DROP NOT NULL;",
    )]);
    assert_cols(
        &db.analyze("SELECT a, b FROM v").unwrap(),
        vec![c("a", int4()), cn("b", int4())],
    );
    assert_cols(
        &db.analyze("SELECT a, b FROM vs").unwrap(),
        vec![c("a", int4()), cn("b", int4())],
    );
    assert_cols(
        &db.analyze("SELECT b FROM vv").unwrap(),
        vec![cn("b", int4())],
    );
    assert_cols(
        &db.analyze("SELECT a, b FROM mv").unwrap(),
        vec![c("a", int4()), cn("b", int4())],
    );
}

// ── View nullability follows the table hierarchy ───────────────────────────

/// Apply `migrations` and check each query's columns against `after`;
/// without the last migration, every one of those columns is NOT NULL.
#[track_caller]
fn follows_hierarchy(migrations: &[&str], queries: &[(&str, Vec<ColSpec>)]) {
    let named: Vec<(&str, &str)> = migrations.iter().map(|m| ("m.sql", *m)).collect();
    let before = build_db(&named[..named.len() - 1]);
    let after = build_db(&named);
    for (query, cols) in queries {
        let all_not_null = cols
            .iter()
            .map(|col| ColSpec {
                nullable: false,
                ..col.clone()
            })
            .collect();
        assert_cols(&before.analyze(query).unwrap(), all_not_null);
        assert_cols(&after.analyze(query).unwrap(), cols.clone());
    }
}

#[test]
fn view_nullability_follows_default_partition_created() {
    // A: PG 19 returns the NULL key the default partition holds through vp
    // and through vv, the view over it.
    follows_hierarchy(
        &[
            "CREATE TABLE p (k int, v text) PARTITION BY RANGE (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
             CREATE VIEW vp AS SELECT k, v FROM p;
             CREATE VIEW vv AS SELECT k FROM vp;",
            "CREATE TABLE pd PARTITION OF p DEFAULT;
             INSERT INTO pd VALUES (NULL, 'x');",
        ],
        &[
            ("SELECT k FROM vp", vec![cn("k", int4())]),
            ("SELECT k FROM vv", vec![cn("k", int4())]),
        ],
    );
}

#[test]
fn view_nullability_follows_default_partition_attached() {
    // A2.
    follows_hierarchy(
        &[
            "CREATE TABLE p (k int, v text) PARTITION BY RANGE (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
             CREATE TABLE pd (k int, v text);
             CREATE VIEW vp AS SELECT k, v FROM p;
             CREATE VIEW vv AS SELECT k FROM vp;",
            "ALTER TABLE p ATTACH PARTITION pd DEFAULT;
             INSERT INTO pd VALUES (NULL, 'x');",
        ],
        &[
            ("SELECT k FROM vp", vec![cn("k", int4())]),
            ("SELECT k FROM vv", vec![cn("k", int4())]),
        ],
    );
}

#[test]
fn view_nullability_follows_null_list_partition() {
    // A3.
    follows_hierarchy(
        &[
            "CREATE TABLE p (k int) PARTITION BY LIST (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1, 2);
             CREATE VIEW vp AS SELECT k FROM p;",
            "CREATE TABLE pn PARTITION OF p FOR VALUES IN (NULL);
             INSERT INTO pn VALUES (NULL);",
        ],
        &[("SELECT k FROM vp", vec![cn("k", int4())])],
    );
}

#[test]
fn view_nullability_follows_subpartition_created() {
    // A4: the new partition is p1's, the view p's.
    follows_hierarchy(
        &[
            "CREATE TABLE p (k int, v int) PARTITION BY RANGE (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (v);
             CREATE TABLE p11 PARTITION OF p1 FOR VALUES FROM (0) TO (10);
             CREATE VIEW vp AS SELECT k, v FROM p;",
            "CREATE TABLE p1d PARTITION OF p1 DEFAULT;
             INSERT INTO p1d VALUES (1, NULL);",
        ],
        &[("SELECT k, v FROM vp", vec![c("k", int4()), cn("v", int4())])],
    );
}

#[test]
fn view_nullability_follows_inheritance_child_created() {
    // B1.
    follows_hierarchy(
        &[
            "CREATE TABLE p (a int NOT NULL NO INHERIT);
             CREATE VIEW v AS SELECT a FROM p;",
            "CREATE TABLE c (a int) INHERITS (p);
             INSERT INTO c VALUES (NULL);",
        ],
        &[("SELECT a FROM v", vec![cn("a", int4())])],
    );
}

#[test]
fn view_nullability_follows_alter_inherit() {
    // B2.
    follows_hierarchy(
        &[
            "CREATE TABLE p (a int NOT NULL NO INHERIT);
             CREATE TABLE c (a int);
             INSERT INTO c VALUES (NULL);
             CREATE VIEW v AS SELECT a FROM p;",
            "ALTER TABLE c INHERIT p;",
        ],
        &[("SELECT a FROM v", vec![cn("a", int4())])],
    );
}

#[test]
fn view_nullability_follows_grandchild_created() {
    // B3.
    follows_hierarchy(
        &[
            "CREATE TABLE p (a int NOT NULL NO INHERIT);
             CREATE TABLE c (a int NOT NULL NO INHERIT) INHERITS (p);
             CREATE VIEW vp AS SELECT a FROM p;
             CREATE VIEW vc AS SELECT a FROM c;",
            "CREATE TABLE g (a int) INHERITS (c);
             INSERT INTO g VALUES (NULL);",
        ],
        &[
            ("SELECT a FROM vp", vec![cn("a", int4())]),
            ("SELECT a FROM vc", vec![cn("a", int4())]),
        ],
    );
}

#[test]
fn view_nullability_kept_by_not_null_child() {
    // B4: the child guarantees the column too.
    follows_hierarchy(
        &[
            "CREATE TABLE p (a int NOT NULL NO INHERIT);
             CREATE VIEW v AS SELECT a FROM p;",
            "CREATE TABLE c (a int NOT NULL) INHERITS (p);",
        ],
        &[("SELECT a FROM v", vec![c("a", int4())])],
    );
}

#[test]
fn view_nullability_follows_child_of_no_inherit_check() {
    // B5: the parent's CHECK doesn't bind the child.
    follows_hierarchy(
        &[
            "CREATE TABLE p (a int CHECK (a IS NOT NULL) NO INHERIT);
             CREATE VIEW v AS SELECT a FROM p;",
            "CREATE TABLE c (a int) INHERITS (p);
             INSERT INTO c VALUES (NULL);",
        ],
        &[("SELECT a FROM v", vec![cn("a", int4())])],
    );
}

#[test]
fn view_nullability_follows_child_drop_not_null() {
    // E.
    follows_hierarchy(
        &[
            "CREATE TABLE p (a int NOT NULL NO INHERIT);
             CREATE TABLE c (a int NOT NULL) INHERITS (p);
             CREATE VIEW v AS SELECT a FROM p;",
            "ALTER TABLE c ALTER a DROP NOT NULL;
             INSERT INTO c VALUES (NULL);",
        ],
        &[("SELECT a FROM v", vec![cn("a", int4())])],
    );
}

#[test]
fn view_nullability_follows_grandchild_drop_not_null() {
    // E2.
    follows_hierarchy(
        &[
            "CREATE TABLE p (a int NOT NULL NO INHERIT);
             CREATE TABLE c (a int NOT NULL NO INHERIT) INHERITS (p);
             CREATE TABLE g (a int NOT NULL) INHERITS (c);
             CREATE VIEW vp AS SELECT a FROM p;
             CREATE VIEW vc AS SELECT a FROM c;",
            "ALTER TABLE g ALTER a DROP NOT NULL;
             INSERT INTO g VALUES (NULL);",
        ],
        &[
            ("SELECT a FROM vp", vec![cn("a", int4())]),
            ("SELECT a FROM vc", vec![cn("a", int4())]),
        ],
    );
}

const DETACHED_PARTITION: &str = "CREATE TABLE t (id int, a int4) PARTITION BY LIST ((a + 1));
     CREATE TABLE t_p0 PARTITION OF t FOR VALUES IN (0, 100);
     CREATE VIEW v AS SELECT a FROM t_p0;
     CREATE MATERIALIZED VIEW mv AS SELECT a FROM t_p0;";

#[test]
fn view_nullability_follows_detach_partition() {
    // C: only the partition's bound kept `a` NOT NULL.
    follows_hierarchy(
        &[DETACHED_PARTITION, "ALTER TABLE t DETACH PARTITION t_p0;"],
        &[
            ("SELECT a FROM v", vec![cn("a", int4())]),
            ("SELECT a FROM mv", vec![cn("a", int4())]),
        ],
    );
}

#[test]
fn view_nullability_follows_partition_attached_again() {
    // C2: the bound holds again for the view; the materialized view's rows
    // are those of its last REFRESH.
    let mut migrations = vec![
        ("0001.sql", DETACHED_PARTITION),
        ("0002.sql", "ALTER TABLE t DETACH PARTITION t_p0;"),
        (
            "0003.sql",
            "ALTER TABLE t ATTACH PARTITION t_p0 FOR VALUES IN (0, 100);",
        ),
    ];
    let db = build_db(&migrations);
    assert_cols(
        &db.analyze("SELECT a FROM v").unwrap(),
        vec![c("a", int4())],
    );
    assert_cols(
        &db.analyze("SELECT a FROM mv").unwrap(),
        vec![cn("a", int4())],
    );
    migrations.push(("0004.sql", "REFRESH MATERIALIZED VIEW mv;"));
    let db = build_db(&migrations);
    assert_cols(
        &db.analyze("SELECT a FROM mv").unwrap(),
        vec![c("a", int4())],
    );
}

#[test]
fn view_nullability_follows_detached_subpartition() {
    // C3: `id` stays NOT NULL by t_p0_1's own bound.
    follows_hierarchy(
        &[
            "CREATE TABLE t (id int, a int4) PARTITION BY LIST ((a + 1));
             CREATE TABLE t_p0 PARTITION OF t FOR VALUES IN (0, 100) PARTITION BY RANGE (id);
             CREATE TABLE t_p0_1 PARTITION OF t_p0 FOR VALUES FROM (0) TO (10);
             CREATE VIEW v AS SELECT id, a FROM t_p0_1;",
            "ALTER TABLE t DETACH PARTITION t_p0;
             INSERT INTO t_p0_1 VALUES (1, NULL);",
        ],
        &[(
            "SELECT id, a FROM v",
            vec![c("id", int4()), cn("a", int4())],
        )],
    );
}

#[test]
fn view_nullability_follows_parent_constraint_dropped() {
    // D: the CHECK leaves p1 with p's.
    follows_hierarchy(
        &[
            "CREATE TABLE p (k int, v int CHECK (v IS NOT NULL)) PARTITION BY RANGE (k);
             CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
             CREATE VIEW v1 AS SELECT k, v FROM p1;",
            "ALTER TABLE p DROP CONSTRAINT p_v_check;
             INSERT INTO p1 VALUES (1, NULL);",
        ],
        &[("SELECT k, v FROM v1", vec![c("k", int4()), cn("v", int4())])],
    );
}

#[test]
fn view_nullability_follows_inherited_constraint_dropped() {
    // D2.
    follows_hierarchy(
        &[
            "CREATE TABLE p (v int CHECK (v IS NOT NULL));
             CREATE TABLE c () INHERITS (p);
             CREATE VIEW vc AS SELECT v FROM c;",
            "ALTER TABLE p DROP CONSTRAINT p_v_check;
             INSERT INTO c VALUES (NULL);",
        ],
        &[("SELECT v FROM vc", vec![cn("v", int4())])],
    );
}

#[test]
fn view_nullability_follows_set_not_null_and_domains() {
    let db = build_db(&[(
        "0001.sql",
        "CREATE DOMAIN d AS int NOT NULL;
         CREATE TABLE t (a int, x d);
         CREATE VIEW v AS SELECT a, x FROM t;
         ALTER TABLE t ALTER COLUMN a SET NOT NULL;
         ALTER DOMAIN d DROP NOT NULL;",
    )]);
    assert_cols(
        &db.analyze("SELECT a, x FROM v").unwrap(),
        vec![c("a", int4()), cn("x", domain("public", "d", int4()))],
    );
}

#[test]
fn view_over_renamed_column_becomes_nullable_conservatively() {
    // The stored body names the old column, so it can't be re-analyzed;
    // DROP NOT NULL may have introduced NULLs, so the view goes nullable.
    let db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int NOT NULL, b int NOT NULL);
         CREATE VIEW v AS SELECT a, b FROM t;
         ALTER TABLE t RENAME COLUMN b TO c;
         ALTER TABLE t ALTER COLUMN c DROP NOT NULL;",
    )]);
    let info = db.analyze("SELECT b FROM v").unwrap();
    assert_cols(&info, vec![cn("b", int4())]);
}

#[test]
fn star_views_depend_on_every_expanded_column() {
    // PG 18: 2BP01 cannot drop column c of table t because other objects
    // depend on it (view vs depends on column c of table t) — the view's
    // `*` was expanded to every column. Same for `t.*` and ALTER TYPE.
    for view in [
        "CREATE VIEW vs AS SELECT * FROM t;",
        "CREATE VIEW vs AS SELECT t.* FROM t;",
        "CREATE VIEW vs AS SELECT x.* FROM t AS x;",
    ] {
        let err = try_apply(&[
            ("0001.sql", "CREATE TABLE t (a int, c int);"),
            ("0002.sql", view),
            ("0003.sql", "ALTER TABLE t DROP COLUMN c;"),
        ])
        .expect_err(view);
        assert!(
            err.to_string()
                .starts_with("cannot drop column c of table t because other objects depend on it"),
            "{view}\n  got: {err}"
        );
    }
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (a int, c int); CREATE VIEW vs AS SELECT * FROM t;
         ALTER TABLE t ALTER COLUMN c TYPE bigint;",
    )])
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("cannot alter type of a column used by a view or rule"),
        "{err}"
    );
}

#[test]
fn not_null_domain_column_of_a_view_is_nullable() {
    // The view's LEFT JOIN produces NULLs, for a view and a materialized
    // view alike.
    let db = build(&[(
        "0001.sql",
        "CREATE DOMAIN d AS int NOT NULL;
         CREATE TABLE t (a int NOT NULL);
         CREATE TABLE u (a int NOT NULL, b d);
         CREATE VIEW v AS SELECT u.b FROM t LEFT JOIN u ON t.a = u.a;
         CREATE MATERIALIZED VIEW mv AS SELECT u.b FROM t LEFT JOIN u ON t.a = u.a;
         CREATE VIEW inner_v AS SELECT u.b FROM u;",
    )]);
    for relation in ["v", "mv"] {
        let q = db.analyze(&format!("SELECT b FROM {relation}")).unwrap();
        assert!(q.columns[0].nullable, "{relation}");
    }
    // Even straight from the table: PG stores a NULL already of the domain
    // type (an empty scalar subquery's) without checking it.
    let q = db.analyze("SELECT b FROM inner_v").unwrap();
    assert!(q.columns[0].nullable);
}

/// A domain with a collation of its own gives it to a value cast to it,
/// whatever collation the value had (parse_collate.c's CoerceToDomain): the
/// column's collation doesn't change here.
#[test]
fn a_cast_to_a_domain_with_a_collation_takes_it() {
    build(&[(
        "0001.sql",
        "CREATE VIEW v AS SELECT ('x'::text)::information_schema.sql_identifier AS b;
         CREATE OR REPLACE VIEW v AS SELECT ('x'::name)::information_schema.sql_identifier AS b;",
    )]);
}

#[test]
fn view_and_materialized_view_ddl_follows_postgres_checks() {
    let t = "CREATE TABLE t (a int, b text);";
    assert_ddl_rejections(&[
        (
            "CREATE TABLE t (a int, b text);
             CREATE VIEW v AS SELECT b FROM t;",
            "CREATE OR REPLACE VIEW v AS SELECT b COLLATE \"C\" AS b FROM t;",
            "cannot change collation of view column \"b\" from \"default\" to \"C\"",
        ),
        (
            t,
            "CREATE VIEW v AS SELECT a INTO t2 FROM t;",
            "views must not contain SELECT INTO",
        ),
        (
            t,
            "CREATE VIEW v AS WITH x AS (INSERT INTO t VALUES (1) RETURNING a) SELECT a FROM x;",
            "views must not contain data-modifying statements in WITH",
        ),
        (
            "CREATE TEMP TABLE tt (a int);",
            "CREATE MATERIALIZED VIEW mv AS SELECT a FROM tt;",
            "materialized views must not use temporary objects",
        ),
        (
            "",
            "CREATE MATERIALIZED VIEW mv AS SELECT $1::int AS x;",
            "there is no parameter $1",
        ),
        (
            "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS x;",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY mv;",
            "cannot refresh materialized view \"public.mv\" concurrently",
        ),
        (
            "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS x WITH NO DATA;
             CREATE UNIQUE INDEX ON mv (x);",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY mv;",
            "CONCURRENTLY cannot be used when the materialized view is not populated",
        ),
        (t, "ALTER VIEW t RENAME TO t9;", "\"t\" is not a view"),
        (
            t,
            "ALTER SEQUENCE t RENAME TO t9;",
            "\"t\" is not a sequence",
        ),
        (
            t,
            "ALTER MATERIALIZED VIEW t RENAME TO t9;",
            "\"t\" is not a materialized view",
        ),
    ]);
    build(&[(
        "0001.sql",
        "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS x WITH NO DATA;
         CREATE UNIQUE INDEX ON mv (x);
         REFRESH MATERIALIZED VIEW mv;
         REFRESH MATERIALIZED VIEW CONCURRENTLY mv;",
    )]);
}

#[test]
fn a_view_loop_fails_what_the_rewriter_expands() {
    // Views made to read each other: PG stores what merely names the loop
    // and fails whatever it rewrites — a statement it runs, the query
    // CREATE TABLE AS / CREATE MATERIALIZED VIEW fill a relation with, a
    // SQL function body fmgr_sql_validator checks, the rules a statement
    // fires. The analyzer accepted all of them.
    const LOOP: &str = "CREATE TABLE t (a int);
         CREATE VIEW v2 AS SELECT a FROM t;
         CREATE VIEW v3 AS SELECT a FROM v2;
         CREATE OR REPLACE VIEW v2 AS SELECT a FROM v3;";
    let rejected = [
        ("CREATE TABLE c AS SELECT * FROM v2;", "v2"),
        ("CREATE TABLE c (x) AS SELECT * FROM v2;", "v2"),
        ("CREATE TABLE c AS SELECT (SELECT a FROM v3);", "v3"),
        (
            "CREATE TABLE c AS WITH x AS (SELECT * FROM v2) SELECT 1;",
            "v2",
        ),
        ("SELECT * INTO c FROM v2;", "v2"),
        ("CREATE MATERIALIZED VIEW m AS SELECT * FROM v2;", "v2"),
        (
            "CREATE MATERIALIZED VIEW m AS SELECT * FROM v2 WITH NO DATA;
             REFRESH MATERIALIZED VIEW m;",
            "v2",
        ),
        (
            "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE sql AS 'SELECT a FROM v2';",
            "v2",
        ),
        (
            "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE sql
             BEGIN ATOMIC SELECT a FROM v2; END;",
            "v2",
        ),
        (
            "CREATE FUNCTION f() RETURNS void LANGUAGE sql
             AS 'INSERT INTO t SELECT a FROM v3';",
            "v3",
        ),
        (
            "CREATE FUNCTION f() RETURNS void LANGUAGE sql
             AS 'CREATE TABLE z (a int); SELECT a FROM v2';",
            "v2",
        ),
        (
            "CREATE PROCEDURE p() LANGUAGE sql BEGIN ATOMIC SELECT a FROM v2; END;",
            "v2",
        ),
        ("INSERT INTO t SELECT a FROM v2;", "v2"),
        ("UPDATE t SET a = 1 WHERE a IN (SELECT a FROM v2);", "v2"),
        ("DELETE FROM t USING v3;", "v3"),
        ("EXPLAIN SELECT * FROM v2;", "v2"),
        (
            "EXPLAIN CREATE TABLE c AS SELECT * FROM v2 WITH NO DATA;",
            "v2",
        ),
        ("PREPARE q AS SELECT * FROM v2;", "v2"),
        ("COPY (SELECT * FROM v2) TO STDOUT;", "v2"),
        (
            "CREATE RULE r AS ON INSERT TO t DO ALSO SELECT * FROM v2;
             INSERT INTO t VALUES (1);",
            "v2",
        ),
        (
            "CREATE RULE r AS ON INSERT TO t WHERE EXISTS (SELECT FROM v3) DO ALSO SELECT 1;
             INSERT INTO t VALUES (1);",
            "v3",
        ),
        (
            "CREATE TABLE tv (a int);
             CREATE VIEW vv AS SELECT a FROM tv;
             CREATE RULE r AS ON INSERT TO vv DO INSTEAD INSERT INTO tv SELECT a FROM v2;
             INSERT INTO vv VALUES (1);",
            "v2",
        ),
        // A rule fired by a rule's action.
        (
            "CREATE TABLE tv (a int);
             CREATE TABLE tw (a int);
             CREATE RULE ra AS ON INSERT TO tv DO ALSO INSERT INTO tw VALUES (new.a);
             CREATE RULE rb AS ON INSERT TO tw DO ALSO SELECT FROM v3;
             INSERT INTO tv VALUES (1);",
            "v3",
        ),
        // The prepared plan is revalidated: rewritten again.
        (
            "CREATE TABLE tt (a int);
             CREATE VIEW w1 AS SELECT a FROM tt;
             PREPARE q AS SELECT * FROM w1;
             CREATE VIEW w2 AS SELECT a FROM w1;
             CREATE OR REPLACE VIEW w1 AS SELECT a FROM w2;
             EXECUTE q;",
            "w1",
        ),
        (
            "CREATE TABLE tt (a int);
             CREATE VIEW w1 AS SELECT a FROM tt;
             PREPARE q AS SELECT * FROM w1;
             CREATE VIEW w2 AS SELECT a FROM w1;
             CREATE OR REPLACE VIEW w1 AS SELECT a FROM w2;
             CREATE TABLE c AS EXECUTE q WITH NO DATA;",
            "w1",
        ),
        (
            "CREATE TABLE tt (a int);
             CREATE VIEW w1 AS SELECT a FROM tt;
             PREPARE q AS SELECT * FROM w1;
             CREATE VIEW w2 AS SELECT a FROM w1;
             CREATE OR REPLACE VIEW w1 AS SELECT a FROM w2;
             EXPLAIN CREATE TABLE c AS EXECUTE q;",
            "w1",
        ),
    ];
    for (sql, relation) in rejected {
        let err = try_apply(&[("0001.sql", LOOP), ("0002.sql", sql)]).expect_err(sql);
        assert!(
            err.to_string().starts_with(&format!(
                "infinite recursion detected in rules for relation \"{relation}\""
            )),
            "{sql}: {err}"
        );
    }
    // What is only stored, or not filled.
    build(&[
        ("0001.sql", LOOP),
        (
            "0002.sql",
            "CREATE VIEW v4 AS SELECT * FROM v2;
             CREATE OR REPLACE VIEW v3 AS SELECT a FROM v2;
             CREATE TABLE c AS SELECT * FROM v2 WITH NO DATA;
             CREATE MATERIALIZED VIEW m AS SELECT * FROM v2 WITH NO DATA;
             REFRESH MATERIALIZED VIEW m WITH NO DATA;
             -- Polymorphic: only parsed.
             CREATE FUNCTION fp(anyelement) RETURNS SETOF int LANGUAGE sql
                 AS 'SELECT a FROM v2';
             CREATE RULE r AS ON INSERT TO t DO ALSO SELECT * FROM v2;
             -- A rule that doesn't fire for the event.
             CREATE TABLE tu (a int);
             CREATE RULE ru AS ON UPDATE TO tu DO ALSO SELECT * FROM v2;
             INSERT INTO tu VALUES (1);
             CREATE RULE rn AS ON DELETE TO tu DO INSTEAD NOTHING;
             DELETE FROM tu;
             -- The routine's own setting: its validator doesn't check.
             CREATE FUNCTION fs() RETURNS SETOF int LANGUAGE sql AS 'SELECT a FROM v2'
                 SET check_function_bodies = off;
             CREATE FUNCTION ft() RETURNS SETOF int LANGUAGE sql AS 'SELECT a FROM v2'
                 SET check_function_bodies TO off;
             CREATE FUNCTION fu() RETURNS SETOF int LANGUAGE sql
                 SET check_function_bodies = off
                 BEGIN ATOMIC SELECT a FROM v2; END;
             SET check_function_bodies = off;
             CREATE FUNCTION fo() RETURNS SETOF int LANGUAGE sql AS 'SELECT a FROM v2';
             CREATE FUNCTION fa() RETURNS SETOF int LANGUAGE sql
                 BEGIN ATOMIC SELECT a FROM v2; END;",
        ),
    ]);
}

#[test]
fn a_conditional_rule_cannot_notify() {
    // transformRuleStmt: a rule with a WHERE condition adds it to each
    // action, which must be a query.
    let err = try_apply(&[(
        "0001.sql",
        "CREATE TABLE t (a int);
         CREATE RULE r AS ON INSERT TO t WHERE new.a > 0 DO ALSO NOTIFY x;",
    )])
    .unwrap_err();
    assert!(
        err.to_string().starts_with(
            "rules with WHERE conditions can only have SELECT, INSERT, UPDATE, or DELETE actions"
        ),
        "{err}"
    );
    build(&[(
        "0001.sql",
        "CREATE TABLE t (a int);
         CREATE RULE r AS ON INSERT TO t DO ALSO NOTIFY x;
         CREATE RULE r2 AS ON INSERT TO t WHERE new.a > 0 DO ALSO SELECT 1;",
    )]);
}

#[test]
fn a_view_selecting_a_field_of_a_row_depends_on_that_column() {
    // `(t).a` is the Var of column `a` (ParseComplexProjection), not a
    // whole-row read: the view depends on the column.
    let mut db = build_db(&[(
        "0001.sql",
        "CREATE TABLE t (a int, b int);
         CREATE VIEW v AS SELECT (t).a FROM t;",
    )]);
    for (sql, message) in [
        (
            "ALTER TABLE t DROP COLUMN a;",
            "cannot drop column a of table t because other objects depend on it (view v \
             depends on column a of table t)",
        ),
        (
            "ALTER TABLE t ALTER a TYPE bigint;",
            "cannot alter type of a column used by a view or rule",
        ),
    ] {
        let err = db.apply_sql(sql).expect_err(sql);
        assert!(err.to_string().starts_with(message), "{sql}\n  got: {err}");
    }
    db.apply_sql("ALTER TABLE t DROP COLUMN b;").unwrap();
}

#[test]
fn unlogged_materialized_view_is_rejected() {
    // PG 19 transformCreateTableAsStmt: 0A000.
    assert_ddl_rejections(&[(
        "CREATE TABLE t (a int);",
        "CREATE UNLOGGED MATERIALIZED VIEW mv AS SELECT a FROM t;",
        "materialized views cannot be unlogged",
    )]);
}

#[test]
fn a_stored_query_cannot_hold_a_role_or_database_constant() {
    // find_expr_references_walker records no dependency on a role or a
    // database: a view, a materialized view, a rule or a SQL-standard
    // body holding a `regrole` / `regdatabase` constant is refused. A
    // regclass one names a relation, a string body is stored as text and
    // a plain CREATE TABLE AS keeps no query.
    let mut db = build_db(&[("0001.sql", "CREATE TABLE t (a int);")]);
    for (sql, typname) in [
        (
            "CREATE VIEW v AS SELECT 'postgres'::regrole AS r;",
            "regrole",
        ),
        (
            "CREATE VIEW v AS SELECT 'postgres'::regdatabase AS r;",
            "regdatabase",
        ),
        (
            "CREATE VIEW v AS SELECT 'postgres'::regrole::oid AS r;",
            "regrole",
        ),
        (
            "CREATE VIEW v AS SELECT r FROM (SELECT 'postgres'::regrole AS r) s;",
            "regrole",
        ),
        (
            "CREATE MATERIALIZED VIEW v AS SELECT 'postgres'::regrole AS r;",
            "regrole",
        ),
        (
            "CREATE RULE r AS ON INSERT TO t DO ALSO SELECT 'postgres'::regrole;",
            "regrole",
        ),
        (
            "CREATE FUNCTION f() RETURNS regrole LANGUAGE sql RETURN 'postgres'::regrole;",
            "regrole",
        ),
    ] {
        let err = db.apply_sql(sql).expect_err(sql);
        assert!(
            err.to_string().starts_with(&format!(
                "constant of the type {typname} cannot be used here"
            )),
            "{sql}\n  got: {err}"
        );
    }
    db.apply_sql(
        "CREATE VIEW v AS SELECT 'pg_class'::regclass AS r;
         CREATE VIEW w AS SELECT NULL::regrole AS r;
         CREATE TABLE c AS SELECT 'postgres'::regrole AS r;
         CREATE FUNCTION f() RETURNS regrole LANGUAGE sql AS 'SELECT ''postgres''::regrole';",
    )
    .unwrap();
}
