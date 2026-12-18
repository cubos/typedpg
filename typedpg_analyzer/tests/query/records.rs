//! RECORD / composite types: `ROW(...)` constructors, user-defined composite
//! types (`CREATE TYPE foo AS (...)`), table rows treated as composite values
//! (`alias.*`, bare-alias row reference), set-returning functions with
//! `OUT`/`TABLE` parameters, `RETURNS RECORD`, indirection (`(expr).field`)
//! over each producer, and row comparisons.
//!
//! What we exercise:
//! - `ROW(a, b, …)` typed as the pseudo `record` type, never NULL itself.
//! - User composite types as column types, function returns, parameters and
//!   nested fields (composite-of-composite, domain-over-composite).
//! - `(rel).field` indirection on tables, ROW expressions and SRFs.
//! - SRFs with `OUT`/`TABLE` args expanding to named columns in `FROM`.
//! - `RETURNS RECORD` / `RETURNS TABLE` user functions and how their output
//!   surfaces in the analyzer.
//! - Row equality / ordering operators (`= < > <= >= <>`) on row constructors.

use crate::common::*;

fn setup() -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TYPE address AS (
             street TEXT,
             city   TEXT,
             zip    TEXT
         );
         CREATE TYPE point2d AS (
             x FLOAT8,
             y FLOAT8
         );
         CREATE TYPE company AS (
             name TEXT,
             hq   address
         );
         CREATE DOMAIN address_dom AS address;
         CREATE TABLE users (
             id      BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
             name    TEXT NOT NULL,
             age     INT,
             home    address,
             work    address NOT NULL
         );
         CREATE TABLE companies (
             id   BIGINT PRIMARY KEY,
             info company NOT NULL
         );
         CREATE TABLE points (
             id BIGINT PRIMARY KEY,
             p  point2d NOT NULL
         );",
    )
    .unwrap();
    db
}

// ── ROW(...) constructor ─────────────────────────────────────────────────────

#[test]
fn row_literal_surfaces_anon_record_with_inferred_shape() {
    let db = setup();
    // The analyzer captures the static shape of `ROW(...)` and surfaces it
    // as `Type::AnonymousRecord` with positional names `f1`, `f2`, …
    // (mirrors PG's typmod-driven RecordCacheArray, but at compile time).
    // Bare string literals stay `unknown` inside ROW until forced by context;
    // we cast `::text` here so the shape is fully concrete.
    let s = db
        .analyze("SELECT ROW(1, 'hello'::text, true) AS r")
        .unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            anon_record(vec![
                rf("f1", int4()),
                rf("f2", text()),
                rf("f3", bool_ty()),
            ]),
        )],
    );
}

#[test]
fn row_literal_is_never_null() {
    let db = setup();
    // The ROW value itself is never NULL even when every element is — the
    // composite container exists. Each NULL-typed element is tracked
    // individually as nullable in the shape.
    let s = db
        .analyze("SELECT ROW(NULL::int4, NULL::text) AS r")
        .unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            anon_record(vec![rfn("f1", int4()), rfn("f2", text())]),
        )],
    );
}

#[test]
fn row_from_table_columns() {
    let db = setup();
    // Column refs feed their resolved types straight into the inferred shape.
    let s = db
        .analyze("SELECT ROW(u.id, u.name, u.age) AS r FROM users u")
        .unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            anon_record(vec![rf("f1", int8()), rf("f2", text()), rfn("f3", int4())]),
        )],
    );
}

#[test]
fn row_with_subquery_param() {
    let db = setup();
    // Element-wise typing inside ROW must still register parameters and
    // resolve them against the surrounding context (here, comparison with
    // a NOT NULL int4 column).
    let s = db
        .analyze(
            "SELECT u.id FROM users u \
             WHERE ROW(u.age, u.name) = ROW($p1, $p2)",
        )
        .unwrap();
    assert_cols(&s, vec![c("id", int8())]);
    assert_params(&s, vec![p(int4()), p(text())]);
}

#[test]
fn nested_row_constructor() {
    let db = setup();
    // ROW(scalar, ROW(...)) recurses: outer field 2 carries the inner row's
    // shape as another AnonymousRecord.
    let s = db.analyze("SELECT ROW(1, ROW(2, 3)) AS nested").unwrap();
    assert_cols(
        &s,
        vec![c(
            "nested",
            anon_record(vec![
                rf("f1", int4()),
                rf("f2", anon_record(vec![rf("f1", int4()), rf("f2", int4())])),
            ]),
        )],
    );
}

#[test]
fn row_comparison_equality() {
    let db = setup();
    let s = db.analyze("SELECT ROW(1, 2) = ROW(1, 2) AS e").unwrap();
    assert_cols(&s, vec![c("e", bool_ty())]);
}

#[test]
fn row_comparison_inequality() {
    let db = setup();
    let s = db.analyze("SELECT ROW(1, 2) <> ROW(3, 4) AS neq").unwrap();
    assert_cols(&s, vec![c("neq", bool_ty())]);
}

#[test]
fn row_comparison_less_than() {
    let db = setup();
    // PG's record `<` operator does field-wise lexicographic compare.
    let s = db
        .analyze("SELECT ROW(1, 'a') < ROW(2, 'b') AS lt")
        .unwrap();
    assert_cols(&s, vec![c("lt", bool_ty())]);
}

#[test]
fn row_comparison_greater_equal() {
    let db = setup();
    let s = db
        .analyze("SELECT ROW(1, 2, 3) >= ROW(1, 2, 3) AS ge")
        .unwrap();
    assert_cols(&s, vec![c("ge", bool_ty())]);
}

#[test]
fn implicit_row_in_where() {
    let db = setup();
    // `(a, b) = (c, d)` — implicit ROW form. Same operator under the hood.
    let s = db
        .analyze("SELECT id FROM users WHERE (id, name) = ($p1, $p2)")
        .unwrap();
    assert_cols(&s, vec![c("id", int8())]);
    assert_params(&s, vec![p(int8()), p(text())]);
}

// ── User composite columns ───────────────────────────────────────────────────

#[test]
fn select_composite_column_surfaces_named_composite() {
    let db = setup();
    // A column of composite type is surfaced as `Type::Composite` with
    // both the schema-qualified identity *and* the decomposed field
    // shape — the name lines up with PG's wire-protocol Describe OID
    // while the shape lets downstream code synthesize per-field
    // accessors without a catalog round-trip.
    let s = db.analyze("SELECT id, work FROM users").unwrap();
    assert_cols(
        &s,
        vec![
            c("id", int8()),
            c(
                "work",
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text()),
                    ],
                ),
            ),
        ],
    );
}

#[test]
fn nullable_composite_column_stays_nullable() {
    let db = setup();
    // `home` is nullable (no NOT NULL) — column nullability is a property
    // of the site, not the composite type itself.
    let s = db.analyze("SELECT home FROM users").unwrap();
    assert_cols(
        &s,
        vec![cn(
            "home",
            composite(
                "public",
                "address",
                vec![
                    rfn("street", text()),
                    rfn("city", text()),
                    rfn("zip", text()),
                ],
            ),
        )],
    );
}

#[test]
fn indirection_field_on_composite_column() {
    let db = setup();
    // `(u.work).city` reads a field out of a composite column; field
    // nullability is OR'd with the enclosing column's nullability.
    // `work` is NOT NULL but its `city` field has no NOT NULL declared.
    let s = db
        .analyze("SELECT (u.work).city AS city FROM users u")
        .unwrap();
    assert_cols(&s, vec![cn("city", text())]);
}

#[test]
fn indirection_field_propagates_outer_null() {
    let db = setup();
    // Even if the field had been NOT NULL, accessing it through a NULLABLE
    // composite column makes the result nullable.
    let s = db
        .analyze("SELECT (u.home).street AS street FROM users u")
        .unwrap();
    assert_cols(&s, vec![cn("street", text())]);
}

#[test]
fn indirection_unknown_field_errors() {
    let db = setup();
    assert_analyze_err!(
        db.analyze("SELECT (u.work).inexistente FROM users u"),
        AnalyzeError::UndefinedColumn(_),
        "column \"inexistente\" not found in data type address",
    );
}

#[test]
fn indirection_chain_through_nested_composite() {
    // `company.hq` is itself a composite (`address`); `(c.info).hq.city`
    // walks two indirection steps through the nested composite.
    let db = setup();
    let s = db
        .analyze("SELECT (c.info).hq AS hq FROM companies c")
        .unwrap();
    assert_eq!(
        col(&s, "hq").pg_type,
        composite(
            "public",
            "address",
            vec![
                rfn("street", text()),
                rfn("city", text()),
                rfn("zip", text()),
            ],
        )
    );
}

#[test]
fn indirection_two_levels_deep() {
    let db = setup();
    let s = db
        .analyze("SELECT ((c.info).hq).city AS city FROM companies c")
        .unwrap();
    assert_eq!(col(&s, "city").pg_type, text());
}

// ── Composite parameters & DML ───────────────────────────────────────────────

#[test]
fn insert_composite_param_surfaces_anon_record() {
    let db = setup();
    // The composite column expects an anonymous record param shaped like
    // the `address` type.
    let s = db
        .analyze("INSERT INTO users (name, work) VALUES ($p1, $p2) RETURNING id")
        .unwrap();
    assert_params(
        &s,
        vec![
            p(text()),
            p(composite(
                "public",
                "address",
                vec![
                    rfn("street", text()),
                    rfn("city", text()),
                    rfn("zip", text()),
                ],
            )),
        ],
    );
}

#[test]
fn update_composite_field_via_row_ctor() {
    let db = setup();
    // Update an entire composite column with a ROW expression. The ROW
    // itself types as record — coercion to the column's composite type
    // happens at the assignment site.
    let s = db
        .analyze("UPDATE users SET work = ROW($p1, $p2, $p3) WHERE id = $p4 RETURNING id")
        .unwrap();
    // Three text params drive the ROW elements, plus the int8 id.
    assert_eq!(s.params.len(), 4);
    assert_eq!(s.params[3].pg_type, int8());
}

// ── Bare table reference (alias-as-row) ──────────────────────────────────────

#[test]
fn bare_alias_resolves_to_composite_value() {
    let db = setup();
    // `SELECT u FROM users u` projects the entire row as the table's
    // implicit composite type (`public.users`), with the column shape
    // populated for downstream `(u).field` resolution.
    let s = db.analyze("SELECT u FROM users u").unwrap();
    let users_record = composite(
        "public",
        "users",
        vec![
            rf("id", int8()),
            rf("name", text()),
            rfn("age", int4()),
            rfn(
                "home",
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text()),
                    ],
                ),
            ),
            rf(
                "work",
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text()),
                    ],
                ),
            ),
        ],
    );
    assert_cols(&s, vec![c("u", users_record)]);
}

#[test]
fn bare_alias_passed_to_row_to_json() {
    let db = setup();
    // Bare-alias row reference inside a composite-consuming function.
    let s = db
        .analyze("SELECT row_to_json(u) AS doc FROM users u")
        .unwrap();
    assert_cols(&s, vec![c("doc", json_ty())]);
}

#[test]
fn star_expansion_to_composite() {
    let db = setup();
    // `u.*` in expression context resolves to the table's composite type
    // (same shape as the bare alias). Used as the input to row_to_json.
    let s = db
        .analyze("SELECT row_to_json(u.*) AS doc FROM users u")
        .unwrap();
    assert_cols(&s, vec![c("doc", json_ty())]);
}

#[test]
fn bare_alias_field_via_indirection() {
    let db = setup();
    // `(u).name` — the row-reference shortcut: `u` is treated as a
    // composite, then `.name` pulls the field out.
    let s = db.analyze("SELECT (u).name AS n FROM users u").unwrap();
    assert_cols(&s, vec![c("n", text())]);
}

#[test]
fn bare_alias_field_nullability_preserved() {
    let db = setup();
    // `users.age` is nullable, so `(u).age` must inherit that.
    let s = db.analyze("SELECT (u).age AS a FROM users u").unwrap();
    assert_cols(&s, vec![cn("a", int4())]);
}

/// makeWholeRowVar for FROM items without a backing relation: a single
/// function keeps its named composite (or scalar) result, everything else
/// — subqueries, CTEs, joins, record functions — is an anonymous record.
#[test]
fn bare_alias_of_non_table_from_items() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL, w text);
         CREATE TABLE s (id int PRIMARY KEY, v int NOT NULL, x text);
         CREATE TYPE comp AS (a int, b text);
         CREATE FUNCTION fc1() RETURNS comp LANGUAGE sql AS 'SELECT 1, ''a''';",
    )
    .unwrap();
    let s = db.analyze("SELECT f FROM fc1() f").unwrap();
    assert!(
        matches!(&s.columns[0].pg_type, Type::Composite { name, .. } if name == "comp"),
        "{:?}",
        s.columns[0].pg_type
    );
    let s = db.analyze("SELECT (f).a FROM fc1() f").unwrap();
    assert_cols(&s, vec![cn("a", int4())]);
    let s = db.analyze("SELECT f FROM upper('x') AS f(c)").unwrap();
    assert_cols(&s, vec![c("f", text())]);
    for sql in [
        "SELECT x FROM jsonb_to_record('{}') AS x(a int)",
        "SELECT q FROM t LEFT JOIN (SELECT 1 a) q ON true",
        "SELECT j FROM (t LEFT JOIN s USING (id)) j",
        "SELECT o FROM fc1() WITH ORDINALITY o",
        "WITH c AS (SELECT 1 AS a) SELECT c FROM c",
    ] {
        let s = db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(s.columns.len(), 1, "{sql}");
        assert!(
            matches!(s.columns[0].pg_type, Type::AnonymousRecord { .. }),
            "{sql}: {:?}",
            s.columns[0].pg_type
        );
    }
    // The subquery is on the nullable side of the LEFT JOIN.
    let s = db
        .analyze("SELECT q FROM t LEFT JOIN (SELECT 1 a) q ON q.a > 1")
        .unwrap();
    assert!(s.columns[0].nullable);
    let s = db
        .analyze(
            "MERGE INTO t USING (SELECT * FROM s) q ON t.id = q.id \
             WHEN NOT MATCHED BY SOURCE THEN UPDATE SET v = 0 RETURNING q.v, q",
        )
        .unwrap();
    assert_eq!(s.columns.len(), 2);
    // A column of the same name still wins over the whole row.
    let s = db.analyze("SELECT q FROM (SELECT 1 AS q) q").unwrap();
    assert_cols(&s, vec![c("q", int4())]);
}

// ── SRFs with OUT / TABLE args ───────────────────────────────────────────────

#[test]
fn srf_with_out_args_in_from_expands_columns() {
    let db = setup();
    // `pg_options_to_table(text[])` is declared as
    // `TABLE(option_name text, option_value text)` — both columns must
    // surface when used in FROM.
    let s = db
        .analyze(
            "SELECT option_name, option_value \
             FROM pg_options_to_table(ARRAY['a=b', 'c=d']::text[])",
        )
        .unwrap();
    assert_eq!(col(&s, "option_name").pg_type, text());
    assert_eq!(col(&s, "option_value").pg_type, text());
}

#[test]
fn srf_with_out_args_indirection_named_field() {
    let db = setup();
    // `(srf(...)).fieldname` — `out_args` lets the analyzer resolve the
    // named field without expanding the call into FROM first.
    let s = db
        .analyze("SELECT (pg_options_to_table(ARRAY['k=v']::text[])).option_name AS opt")
        .unwrap();
    assert_eq!(col(&s, "opt").pg_type, text());
}

#[test]
fn srf_record_field_via_subquery_propagation() {
    // A subquery column whose target was a SRF with out_args carries the
    // record's field list into the outer scope. `(ta.x).n` then resolves
    // through that propagated field info instead of the (opaque) record OID.
    let db = setup();
    let s = db
        .analyze(
            "SELECT (ta.x).n AS idx \
             FROM (SELECT information_schema._pg_expandarray(ARRAY[10, 20]) AS x) ta",
        )
        .unwrap();
    assert_eq!(col(&s, "idx").pg_type, int4());
}

// ── User-defined RETURNS RECORD / RETURNS TABLE ──────────────────────────────

#[test]
fn returns_record_in_from_without_coldeflist_is_rejected() {
    // `RETURNS RECORD` without OUT args and without a column-definition
    // list at the call site (`AS p(a int, b text)`) is rejected by PG at
    // parse_analyze. The analyzer mirrors the wording.
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION pair() RETURNS RECORD AS $$
             SELECT 1, 'x'::text
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    assert_analyze_err!(
        db.analyze("SELECT pair FROM pair()"),
        AnalyzeError::SyntaxError(_),
        "a column definition list is required for functions returning \"record\"\n  \
         help: add one after the alias, e.g. `AS x(a int, b text)`\n",
    );
}

#[test]
fn returns_table_user_function_in_from() {
    // RETURNS TABLE(...) is the modern way to declare a SRF with named
    // output columns. The names must surface as scope columns.
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION pair_tbl() RETURNS TABLE(num INT, label TEXT) AS $$
             SELECT 1, 'x'::text
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    let s = db.analyze("SELECT num, label FROM pair_tbl()").unwrap();
    assert_eq!(col(&s, "num").pg_type, int4());
    assert_eq!(col(&s, "label").pg_type, text());
}

#[test]
fn returns_setof_composite_in_from_expands_fields() {
    // `RETURNS SETOF <composite>` should expose the composite's fields as
    // named columns (functions.rs already does this for built-in catalog
    // composites).
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION all_addresses() RETURNS SETOF address AS $$
             SELECT (work).* FROM users
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    let s = db
        .analyze("SELECT street, city, zip FROM all_addresses()")
        .unwrap();
    assert_eq!(col(&s, "street").pg_type, text());
    assert_eq!(col(&s, "city").pg_type, text());
    assert_eq!(col(&s, "zip").pg_type, text());
}

#[test]
fn returns_composite_scalar_in_select() {
    // `RETURNS <composite>` (no SETOF) — the function call in expression
    // context yields a value of that composite type.
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION default_address() RETURNS address AS $$
             SELECT ROW('main', 'sp', '00000')::address
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    let s = db.analyze("SELECT default_address() AS addr").unwrap();
    assert_eq!(
        col(&s, "addr").pg_type,
        composite(
            "public",
            "address",
            vec![
                rfn("street", text()),
                rfn("city", text()),
                rfn("zip", text()),
            ],
        ),
    );
}

#[test]
fn returns_composite_scalar_indirection() {
    // `(default_address()).city` — composite-returning function fed into
    // indirection.
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION default_address() RETURNS address AS $$
             SELECT ROW('main', 'sp', '00000')::address
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    let s = db
        .analyze("SELECT (default_address()).city AS city")
        .unwrap();
    assert_eq!(col(&s, "city").pg_type, text());
}

// ── Domains over composites ──────────────────────────────────────────────────

#[test]
fn domain_over_composite_indirection() {
    // A DOMAIN wrapping a composite must still allow field access — the
    // analyzer unwraps the domain when resolving fields.
    let mut db = setup();
    db.apply_sql(
        "CREATE TABLE places (
             id   BIGINT PRIMARY KEY,
             addr address_dom NOT NULL
         );",
    )
    .unwrap();
    let s = db
        .analyze("SELECT (p.addr).city AS city FROM places p")
        .unwrap();
    assert_eq!(col(&s, "city").pg_type, text());
}

// ── Composite arrays ─────────────────────────────────────────────────────────

#[test]
fn array_of_composite_subscript_returns_composite() {
    let mut db = setup();
    db.apply_sql(
        "CREATE TABLE locations (
             id    BIGINT PRIMARY KEY,
             addrs address[] NOT NULL
         );",
    )
    .unwrap();
    // Array element access is always nullable (out-of-bounds → NULL),
    // even though the array itself is NOT NULL.
    let s = db
        .analyze("SELECT addrs[1] AS first FROM locations")
        .unwrap();
    assert_cols(
        &s,
        vec![cn(
            "first",
            composite(
                "public",
                "address",
                vec![
                    rfn("street", text()),
                    rfn("city", text()),
                    rfn("zip", text()),
                ],
            ),
        )],
    );
}

#[test]
fn array_of_composite_subscript_then_field() {
    let mut db = setup();
    db.apply_sql(
        "CREATE TABLE locations (
             id    BIGINT PRIMARY KEY,
             addrs address[] NOT NULL
         );",
    )
    .unwrap();
    // Inherits the subscript nullability.
    let s = db
        .analyze("SELECT (addrs[1]).city AS city FROM locations")
        .unwrap();
    assert_cols(&s, vec![cn("city", text())]);
}

// ── Subquery / CTE returning a whole row as a composite ──────────────────────

#[test]
fn subquery_select_bare_alias_yields_composite_column() {
    // `SELECT u FROM users u` projected into a derived table — the outer
    // query still sees the row as the table's implicit composite type
    // (`public.users`), now propagated through the subquery boundary.
    let db = setup();
    let s = db
        .analyze("SELECT t.u FROM (SELECT u FROM users u) t")
        .unwrap();
    let users_record = composite(
        "public",
        "users",
        vec![
            rf("id", int8()),
            rf("name", text()),
            rfn("age", int4()),
            rfn(
                "home",
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text()),
                    ],
                ),
            ),
            rf(
                "work",
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text()),
                    ],
                ),
            ),
        ],
    );
    assert_cols(&s, vec![c("u", users_record)]);
}

#[test]
fn cte_propagating_composite_column() {
    let db = setup();
    let s = db
        .analyze(
            "WITH t AS (SELECT id, work FROM users) \
             SELECT id, work FROM t",
        )
        .unwrap();
    assert_cols(
        &s,
        vec![
            c("id", int8()),
            c(
                "work",
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text()),
                    ],
                ),
            ),
        ],
    );
}

// ── row_to_json / record packaging ───────────────────────────────────────────

#[test]
fn row_to_json_of_row_constructor() {
    let db = setup();
    let s = db
        .analyze("SELECT row_to_json(ROW(1, 'a')) AS doc")
        .unwrap();
    assert_cols(&s, vec![c("doc", json_ty())]);
}

#[test]
fn jsonb_build_object_from_row_fields() {
    let db = setup();
    let s = db
        .analyze(
            "SELECT jsonb_build_object('id', u.id, 'who', u.name) AS doc \
             FROM users u",
        )
        .unwrap();
    assert_eq!(col(&s, "doc").pg_type, jsonb());
}

// ── ROW operator with mismatched arity ───────────────────────────────────────

#[test]
fn row_compare_mismatched_arity_is_rejected() {
    // PG rejects mismatched-arity row compares at parse_analyze; the
    // analyzer mirrors the wording so pg_sanity stays aligned.
    let db = setup();
    assert_analyze_err!(
        db.analyze("SELECT ROW(1) = ROW(1, 2) AS e"),
        AnalyzeError::SyntaxError(_),
        concat!(
            "unequal number of entries in row expressions\n",
            "  ╭────\n",
            "1 │ SELECT ROW(1) = ROW(1, 2) AS e\n",
            "  ·               ─\n",
            "  ╰────\n",
        ),
    );
}

// ── VALUES-derived record-shaped relation ────────────────────────────────────

#[test]
fn values_with_column_alias_list_acts_like_record_row() {
    let db = setup();
    // `(VALUES ...) AS v(a, b)` is the canonical anonymous record-shaped
    // relation; column types come from the first row's element types.
    let s = db
        .analyze(
            "SELECT v.a, v.b \
             FROM (VALUES (1, 'x'::text), (2, 'y'::text)) AS v(a, b)",
        )
        .unwrap();
    assert_eq!(col(&s, "a").pg_type, int4());
    assert_eq!(col(&s, "b").pg_type, text());
}

// ── Static shape tracking (typmod-style) ─────────────────────────────────────

#[test]
fn row_field_nullability_per_element() {
    let db = setup();
    // `users.id` is NOT NULL but `users.age` is nullable; the inferred shape
    // must mirror that per-element.
    let s = db
        .analyze("SELECT ROW(u.id, u.age) AS r FROM users u")
        .unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            anon_record(vec![rf("f1", int8()), rfn("f2", int4())]),
        )],
    );
}

#[test]
fn row_with_typed_param_pinned_via_shape() {
    let db = setup();
    // `ROW($p1::int4, $p2::text)` carries an inferred shape with concrete
    // types; the params survive into the public output.
    let s = db.analyze("SELECT ROW($p1::int4, $p2::text) AS r").unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            anon_record(vec![rf("f1", int4()), rf("f2", text())]),
        )],
    );
    assert_params(&s, vec![p(int4()), p(text())]);
}

#[test]
fn indirection_on_inline_row_resolves_field() {
    let db = setup();
    // `(ROW(...)).fN` resolves through the inline shape — no composite OID
    // involved, no snapshot lookup. Mirrors PG's typmod-driven path.
    let s = db
        .analyze("SELECT (ROW(1::int4, 'x'::text)).f2 AS x")
        .unwrap();
    assert_eq!(col(&s, "x").pg_type, text());
}

#[test]
fn indirection_on_inline_row_unknown_field_errors() {
    let db = setup();
    assert_analyze_err!(
        db.analyze("SELECT (ROW(1::int4, 'x'::text)).nope"),
        AnalyzeError::UndefinedColumn(_),
        "could not identify column \"nope\" in record data type",
    );
}

#[test]
fn subquery_row_target_propagates_shape_to_outer() {
    let db = setup();
    // The shape of `ROW(...)` produced inside a subquery survives the
    // boundary so the outer `(t.r).f1` indirection still resolves.
    let s = db
        .analyze(
            "SELECT (t.r).f2 AS x \
             FROM (SELECT ROW(1::int4, 'x'::text) AS r) t",
        )
        .unwrap();
    assert_eq!(col(&s, "x").pg_type, text());
}

#[test]
fn cast_to_text_drops_shape() {
    let db = setup();
    // Casting away from `record` to a scalar drops the inferred shape — the
    // result is just text.
    let s = db.analyze("SELECT ROW(1, 2)::text AS r").unwrap();
    assert_cols(&s, vec![c("r", text())]);
}

#[test]
fn union_keeps_a_shape_both_arms_agree_on() {
    let db = setup();
    // Both arms produce the same row shape: the column keeps it, a field
    // NULL where either arm's is.
    let s = db
        .analyze(
            "SELECT ROW(1::int4, 'x'::text) AS r \
             UNION ALL SELECT ROW(2::int4, NULL::text) AS r",
        )
        .unwrap();
    assert_eq!(
        without_field_refinements(col(&s, "r").pg_type.clone()),
        anon_record(vec![rf("f1", int4()), rfn("f2", text())])
    );
    // PG reads the shape off the left arm (`expandRecordVariable`), so a
    // field of the column resolves through the set operation.
    let s = db
        .analyze(
            "SELECT (u.r).f2 AS f2 FROM (SELECT ROW(1::int4, 'x'::text) AS r \
             UNION ALL SELECT ROW(2::int4, 'y'::text)) u",
        )
        .unwrap();
    assert_cols(&s, vec![c("f2", text())]);
}

#[test]
fn union_drops_a_shape_the_arms_disagree_on() {
    let db = setup();
    // `record` unifies with `record` whatever the fields: rows of either
    // shape come out, so the column has no static shape.
    let s = db
        .analyze(
            "SELECT ROW(1::int4, 'x'::text) AS r \
             UNION ALL SELECT ROW(2::int4) AS r",
        )
        .unwrap();
    assert_eq!(col(&s, "r").pg_type, basic("pg_catalog", "record"));
}

#[test]
fn coalesce_of_scalar_drops_shape() {
    let db = setup();
    // COALESCE returns a scalar — its result is never a record, so any
    // branch that happened to be record-typed loses its shape at the
    // surface. Result here is NOT NULL because at least one branch (`'x'`)
    // is NOT NULL.
    let s = db.analyze("SELECT COALESCE(NULL, 'x'::text) AS v").unwrap();
    assert_cols(&s, vec![c("v", text())]);
}

// ── Edge cases — ROW(...) constructor ────────────────────────────────────────

#[test]
fn row_with_only_nulls_marks_every_field_nullable() {
    let db = setup();
    // Even though `ROW(...)` itself is non-null, each NULL element is
    // tracked individually in the shape. PG behaves the same: the row
    // exists but every column may be null. (Outer NOT NULL is encoded by
    // using `c` rather than `cn` for the column.)
    let s = db
        .analyze("SELECT ROW(NULL::int4, NULL::text) AS r")
        .unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            anon_record(vec![rfn("f1", int4()), rfn("f2", text())]),
        )],
    );
}

#[test]
fn row_with_arithmetic_inferred_per_field() {
    let db = setup();
    // Each element is its own expression — arithmetic and casts resolve
    // per-position before being captured into the shape.
    let s = db.analyze("SELECT ROW(1 + 2, 'a' || 'b') AS r").unwrap();
    let r = &col(&s, "r").pg_type;
    // f1 is int4 (1 + 2). f2 is text (string concat).
    match r {
        Type::AnonymousRecord { fields } => {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].name, "f1");
            assert_eq!(fields[0].ty, int4());
            assert_eq!(fields[1].name, "f2");
            assert_eq!(fields[1].ty, text());
        }
        other => panic!("expected AnonymousRecord, got {other:?}"),
    }
}

#[test]
fn row_inside_subquery_in_where_arity_check() {
    // PG counts subquery columns at the boundary, so a `ROW(a, b) =
    // (SELECT ROW(...))` mismatches because the inner ROW counts as a
    // single record column. Analyzer mirrors PG's `subquery has too few
    // columns` for the same shape.
    let db = setup();
    assert_analyze_err!(
        db.analyze(
            "SELECT u.id FROM users u \
             WHERE ROW(u.id, u.name) = (SELECT ROW(u2.id, u2.name) FROM users u2 WHERE u2.id = u.id)",
        ),
        AnalyzeError::Invalid(_),
        concat!(
        "subquery has too few columns (subquery has 1, lhs has 2)\n",
        "  ╭────\n",
        "1 │ SELECT u.id FROM users u WHERE ROW(u.id, u.name) = (SELECT ROW(u2.id, u2.name) FROM users u2 WHERE u2.id = u.id)\n",
        "  ·                                                  ─\n",
        "  ╰────\n",
    ),
    );
}

#[test]
fn row_inside_subquery_with_matching_arity_resolves_to_bool() {
    let db = setup();
    // Same shape but the subquery selects two columns directly — arity
    // matches, comparison types as bool.
    let s = db
        .analyze(
            "SELECT u.id FROM users u \
             WHERE ROW(u.id, u.name) = (SELECT u2.id, u2.name FROM users u2 WHERE u2.id = u.id)",
        )
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
}

#[test]
fn row_used_in_order_by_clause() {
    let db = setup();
    // ORDER BY ROW(...) is legal — PG sorts lexicographically by fields.
    let s = db
        .analyze("SELECT u.id FROM users u ORDER BY ROW(u.id, u.name)")
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
}

#[test]
fn row_used_in_distinct_on() {
    let db = setup();
    let s = db
        .analyze(
            "SELECT DISTINCT ON (ROW(u.id, u.name)) u.id, u.name \
             FROM users u ORDER BY ROW(u.id, u.name), u.id",
        )
        .unwrap();
    assert_cols(&s, vec![c("id", int8()), c("name", text())]);
}

#[test]
fn row_in_group_by() {
    let db = setup();
    // GROUP BY accepts a row constructor — semantically the same as listing
    // each element.
    let s = db
        .analyze("SELECT u.id FROM users u GROUP BY ROW(u.id, u.name), u.id")
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
}

#[test]
fn row_in_having_clause() {
    let db = setup();
    // HAVING is just a bool predicate, ROW comparison is fine.
    let s = db
        .analyze(
            "SELECT u.id FROM users u GROUP BY u.id, u.name \
             HAVING ROW(u.id, u.name) > ROW(0::int8, 'a')",
        )
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
}

// ── ROW IS NULL / IS NOT NULL ────────────────────────────────────────────────

#[test]
fn row_is_null_returns_bool() {
    let db = setup();
    // PG's `<row> IS NULL` is true iff every field is NULL — but the
    // analyzer only needs to surface the bool result type.
    let s = db
        .analyze("SELECT ROW(u.id, u.name) IS NULL AS empty FROM users u")
        .unwrap();
    assert_cols(&s, vec![c("empty", bool_ty())]);
}

#[test]
fn row_is_not_null_returns_bool() {
    let db = setup();
    let s = db
        .analyze("SELECT ROW(u.id, u.name) IS NOT NULL AS full FROM users u")
        .unwrap();
    assert_cols(&s, vec![c("full", bool_ty())]);
}

#[test]
fn composite_column_is_null_returns_bool() {
    let db = setup();
    // `composite_col IS NULL` works the same as on a ROW.
    let s = db
        .analyze("SELECT (u.work IS NULL) AS empty FROM users u")
        .unwrap();
    assert_cols(&s, vec![c("empty", bool_ty())]);
}

// ── Comparison combinations ──────────────────────────────────────────────────

#[test]
fn composite_self_comparison_two_aliases() {
    let db = setup();
    // Two aliases of the same composite-typed column compared to each other.
    let s = db
        .analyze(
            "SELECT u1.id FROM users u1 JOIN users u2 ON u1.id = u2.id \
             WHERE u1.work = u2.work",
        )
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
}

#[test]
fn implicit_row_in_predicate_in_clause() {
    let db = setup();
    // `(a, b) IN ((1, 'x'), (2, 'y'))` is the canonical multi-key membership
    // test. Each tuple in the right side must match arity and types.
    let s = db
        .analyze(
            "SELECT id FROM users WHERE (id, name) IN ((1::int8, 'a'::text), (2::int8, 'b'::text))",
        )
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
}

#[test]
fn row_param_against_composite_column() {
    let db = setup();
    // Pass a ROW with three params against a composite column. Each param
    // gets pinned to the composite's field type via the assignment-context
    // coercion (same path as UPDATE).
    let s = db
        .analyze("SELECT id FROM users WHERE work = ROW($p1, $p2, $p3)::address")
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
    // PG resolves `address` from the cast, then pins each $pN to the
    // corresponding declared field type. All three address fields are TEXT.
    assert_params(&s, vec![p(text()), p(text()), p(text())]);
}

// ── Indirection — chains and edge cases ──────────────────────────────────────

#[test]
fn deep_nested_row_indirection_is_rejected() {
    // A field selected out of a ROW is a FieldSelect PG types as plain
    // `record`, with no tuple descriptor: selecting from it again fails at
    // the second step, as in PG.
    let db = setup();
    assert_err_prefix!(
        db.analyze(
            "SELECT ((ROW(1::int4, ROW('a'::text, ROW(true, NULL::int8)))).f2.f2).f1 AS deep"
        ),
        AnalyzeError::UndefinedColumn(_),
        "could not identify column \"f2\" in record data type"
    );
    // The selected record itself comes back with its fields.
    let s = db
        .analyze("SELECT (ROW(1::int4, ROW('a'::text, 2::int4))).f2 AS r")
        .unwrap();
    assert_eq!(
        without_field_refinements(col(&s, "r").pg_type.clone()),
        anon_record(vec![rf("f1", text()), rf("f2", int4())])
    );
}

#[test]
fn record_selected_from_a_record_has_no_shape_for_pg() {
    let db = setup();
    // Through a subquery's column PG's expandRecordVariable fails before
    // looking at the field; `.*` and a projection call fail the same way.
    for sql in [
        "SELECT (s.x).f1 FROM (SELECT (ROW(1, ROW(2, 3))).f2 AS x) s",
        "WITH c AS (SELECT (ROW(1, ROW(2, 3))).f2 AS x) SELECT (x).f1 FROM c",
        "SELECT (s.x).* FROM (SELECT (ROW(1, ROW(2, 3))).f2 AS x) s",
        "SELECT ((ROW(1, ROW(2, 3))).f2).*",
        "SELECT f1(s.x) FROM (SELECT (ROW(1, ROW(2, 3))).f2 AS x) s",
        // A VALUES cell has no shape for PG either.
        "SELECT (s.x).f1 FROM (VALUES (ROW(1, 2))) s(x)",
    ] {
        assert_err_prefix!(
            db.analyze(sql),
            AnalyzeError::WrongObjectType(_),
            "record type has not been registered"
        );
    }
    // Called as a function on the expression, no function matches.
    assert_err_prefix!(
        db.analyze("SELECT f1((ROW(1, ROW(2, 3))).f2)"),
        AnalyzeError::UndefinedFunction(_),
        "function f1(record) does not exist"
    );
    // A function taking any record still accepts it.
    let s = db
        .analyze("SELECT row_to_json(s.x) AS j FROM (SELECT (ROW(1, ROW(2, 3))).f2 AS x) s")
        .unwrap();
    assert_cols(&s, vec![c("j", json_ty())]);
}

#[test]
fn indirection_inline_row_then_arithmetic() {
    let db = setup();
    // `(ROW(...)).fN + N` — field access feeds into arithmetic.
    let s = db
        .analyze("SELECT (ROW(10::int4, 'x'::text)).f1 + 1 AS n")
        .unwrap();
    assert_eq!(col(&s, "n").pg_type, int4());
}

#[test]
fn composite_column_field_in_aggregate() {
    let db = setup();
    let s = db
        .analyze("SELECT COUNT((u.work).city) AS c FROM users u")
        .unwrap();
    assert_cols(&s, vec![c("c", int8())]);
}

#[test]
fn nested_composite_field_in_where() {
    let db = setup();
    // `companies.info.hq.city` — chase two levels of composite to get a TEXT
    // field for a WHERE predicate.
    let s = db
        .analyze("SELECT id FROM companies c WHERE ((c.info).hq).city = $p1")
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
    assert_params(&s, vec![p(text())]);
}

// ── User-defined RETURNS RECORD / OUT params ─────────────────────────────────

#[test]
fn returns_record_with_out_params_named_columns() {
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION split_name(OUT first_name TEXT, OUT last_name TEXT) AS $$
             SELECT 'a'::text, 'b'::text
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    // FROM split_name() should expose both OUT params as columns.
    let s = db
        .analyze("SELECT first_name, last_name FROM split_name()")
        .unwrap();
    assert_eq!(col(&s, "first_name").pg_type, text());
    assert_eq!(col(&s, "last_name").pg_type, text());
}

#[test]
fn user_function_inout_param_appears_in_signature_and_out_args() {
    let mut db = setup();
    // INOUT contributes both to the call signature AND to out_args.
    db.apply_sql("CREATE FUNCTION reflect(INOUT x INT) AS $$ SELECT x $$ LANGUAGE SQL;")
        .unwrap();
    // Calling it as a scalar — INOUT is in arg_types so the call resolves.
    let s = db.analyze("SELECT reflect(42) AS x").unwrap();
    // Single OUT slot returns the OUT value directly.
    assert_eq!(col(&s, "x").pg_type, int4());
}

#[test]
fn returns_table_function_indirection() {
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION pair_tbl() RETURNS TABLE(num INT, label TEXT) AS $$
             SELECT 1, 'x'::text
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    // Indirection on the FuncCall directly: `(pair_tbl()).num` should
    // pull the named OUT arg without expanding the SRF in FROM.
    let s = db.analyze("SELECT (pair_tbl()).num AS n").unwrap();
    assert_eq!(col(&s, "n").pg_type, int4());
}

#[test]
fn returns_table_function_with_filter_in_from() {
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION pair_tbl() RETURNS TABLE(num INT, label TEXT) AS $$
             SELECT 1, 'x'::text
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    let s = db
        .analyze(
            "SELECT t.num FROM pair_tbl() AS t \
             WHERE t.label = $p1",
        )
        .unwrap();
    assert_eq!(col(&s, "num").pg_type, int4());
    assert_params(&s, vec![p(text())]);
}

// ── Composite columns in functions / aggregates ──────────────────────────────

#[test]
fn row_to_json_of_composite_column() {
    let db = setup();
    // Pass an entire composite column to `row_to_json` — should produce
    // json without trouble.
    let s = db
        .analyze("SELECT row_to_json(u.work) AS doc FROM users u")
        .unwrap();
    assert_eq!(col(&s, "doc").pg_type, json_ty());
}

#[test]
fn array_agg_of_composite_column_returns_array_of_composite() {
    let db = setup();
    let s = db
        .analyze("SELECT array_agg(u.work) AS works FROM users u")
        .unwrap();
    let works = &col(&s, "works").pg_type;
    match works {
        Type::Array { element, .. } => {
            assert_eq!(
                **element,
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text())
                    ],
                )
            );
        }
        other => panic!("expected Array<Composite>, got {other:?}"),
    }
}

#[test]
fn array_agg_of_row_constructor() {
    let db = setup();
    // array_agg of an inline ROW: PG reports `record[]`, and the analyzer
    // carries the row's shape into the elements (see records_nested.rs).
    let s = db
        .analyze("SELECT array_agg(ROW(u.id, u.name)) AS rs FROM users u")
        .unwrap();
    assert_cols(
        &s,
        vec![cn(
            "rs",
            array_of(anon_record(vec![rf("f1", int8()), rf("f2", text())])),
        )],
    );
}

/// An array field of a record knows whether its elements can be NULL as
/// an array column does: `ROW(ARRAY[1, NULL])`'s field holds a NULL
/// element, which a `Vec<i32>` could not read.
#[test]
fn array_field_of_a_record_keeps_its_element_nullability() {
    let db = setup();
    let field_elems = |sql: &str| {
        let s = db.analyze(sql).unwrap();
        match &s.columns[0].pg_type {
            Type::AnonymousRecord { fields } => match &fields[0].ty {
                Type::Array {
                    element_nullable, ..
                } => *element_nullable,
                other => panic!("expected an array field, got {other:?}"),
            },
            other => panic!("expected a record, got {other:?}"),
        }
    };
    assert_eq!(field_elems("SELECT ROW(ARRAY[1, NULL]) AS r"), Some(true));
    assert_eq!(
        field_elems("SELECT ROW(ARRAY[1, NULL]::int8[]) AS r"),
        Some(true)
    );
    assert_eq!(
        field_elems("SELECT ROW(array_agg(u.name)) AS r FROM users u"),
        Some(false)
    );
    assert_eq!(
        field_elems("SELECT ROW(array_agg(u.age)) AS r FROM users u"),
        Some(true)
    );
}

#[test]
fn jsonb_agg_of_row_constructor() {
    let db = setup();
    let s = db
        .analyze("SELECT jsonb_agg(ROW(u.id, u.name)) AS docs FROM users u")
        .unwrap();
    assert_eq!(col(&s, "docs").pg_type, jsonb());
}

// ── DML edge cases ───────────────────────────────────────────────────────────

#[test]
fn insert_composite_column_via_typed_row() {
    let db = setup();
    // Explicit cast `ROW(...)::address` — params resolve element-wise via
    // the cast goal.
    let s = db
        .analyze(
            "INSERT INTO users (name, work) \
             VALUES ($p1, ROW($p2, $p3, $p4)::address) RETURNING id",
        )
        .unwrap();
    assert_params(&s, vec![p(text()), p(text()), p(text()), p(text())]);
}

#[test]
fn delete_with_row_predicate() {
    let db = setup();
    let s = db
        .analyze("DELETE FROM users WHERE (id, name) = ($p1, $p2) RETURNING id, name")
        .unwrap();
    assert_cols(&s, vec![c("id", int8()), c("name", text())]);
    assert_params(&s, vec![p(int8()), p(text())]);
}

#[test]
fn update_returning_composite_column_keeps_shape() {
    let db = setup();
    let s = db
        .analyze("UPDATE users SET name = $p1 WHERE id = $p2 RETURNING work")
        .unwrap();
    assert_cols(
        &s,
        vec![c(
            "work",
            composite(
                "public",
                "address",
                vec![
                    rfn("street", text()),
                    rfn("city", text()),
                    rfn("zip", text()),
                ],
            ),
        )],
    );
}

// ── Bare-alias row reference combinations ────────────────────────────────────

#[test]
fn bare_alias_in_function_arg() {
    let db = setup();
    // `row_to_json(u)` — the bare alias resolves to the composite type of
    // `users`, even though `users` doesn't have a CREATE TYPE counterpart;
    // the table's implicit composite type is registered.
    let s = db
        .analyze("SELECT row_to_json(u) AS j FROM users u")
        .unwrap();
    assert_eq!(col(&s, "j").pg_type, json_ty());
}

#[test]
fn star_inside_row_to_json_via_alias() {
    let db = setup();
    // `row_to_json(u.*)` — `.*` in expression position resolves to the
    // table's composite. Same OID as the bare alias path.
    let s = db
        .analyze("SELECT row_to_json(u.*) AS j FROM users u")
        .unwrap();
    assert_eq!(col(&s, "j").pg_type, json_ty());
}

#[test]
fn comparison_between_bare_aliases_of_same_table() {
    let db = setup();
    // PG accepts `t1 = t2` between two aliases of the same table — the
    // implicit composite type is shared.
    let s = db
        .analyze(
            "SELECT u1.id FROM users u1 \
             JOIN users u2 ON u1.id = u2.id \
             WHERE u1 = u2",
        )
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
}

// ── Domain-over-composite combinations ───────────────────────────────────────

#[test]
fn domain_over_composite_in_param() {
    let mut db = setup();
    db.apply_sql(
        "CREATE TABLE places (
             id   BIGINT PRIMARY KEY,
             addr address_dom NOT NULL
         );",
    )
    .unwrap();
    // INSERT param tied to a domain column — surface should preserve the
    // Domain wrapper, with its base set to the composite's anonymous form.
    let s = db
        .analyze("INSERT INTO places (id, addr) VALUES ($p1, $p2) RETURNING id")
        .unwrap();
    assert_eq!(s.params.len(), 2);
    assert_eq!(s.params[0].pg_type, int8());
    // The param surfaces as Domain(address_dom, base = Composite(public.address)).
    match &s.params[1].pg_type {
        Type::Domain { name, base, .. } => {
            assert_eq!(name, "address_dom");
            assert_eq!(
                **base,
                composite(
                    "public",
                    "address",
                    vec![
                        rfn("street", text()),
                        rfn("city", text()),
                        rfn("zip", text())
                    ],
                )
            );
        }
        other => panic!("expected Domain, got {other:?}"),
    }
}

// ── Error / surface invariants ───────────────────────────────────────────────

#[test]
fn record_field_unknown_on_indirection_chain() {
    let db = setup();
    // Wrong field name halfway through a chain still produces a clear
    // error pointing at the missing field.
    assert_analyze_err!(
        db.analyze("SELECT ((c.info).hq).nope FROM companies c"),
        AnalyzeError::UndefinedColumn(_),
        "column \"nope\" not found in data type address",
    );
}

#[test]
fn row_constructor_with_named_aliases_in_subquery() {
    let db = setup();
    // `(VALUES (...)) AS v(a, b)` — the column-alias list gives names to
    // the otherwise-anonymous record; both columns must surface concretely.
    let s = db
        .analyze("SELECT v.a, v.b FROM (VALUES (1::int4, 'x'::text)) AS v(a, b)")
        .unwrap();
    assert_cols(&s, vec![c("a", int4()), c("b", text())]);
}

#[test]
fn nested_anonymous_records_via_subquery_pipeline_is_rejected() {
    // Pipeline: build a ROW with a nested ROW inside, push it through a
    // subquery, then drill into the nested field at the outer level. The
    // first step resolves (PG follows `t.r` to the ROW); the second
    // selects from a FieldSelect of type `record`, which PG can't.
    let db = setup();
    assert_err_prefix!(
        db.analyze(
            "SELECT ((t.r).f2).f1 AS x \
             FROM (SELECT ROW(1::int4, ROW('a'::text, 2::int4)) AS r) t",
        ),
        AnalyzeError::UndefinedColumn(_),
        "could not identify column \"f1\" in record data type"
    );
    let s = db
        .analyze("SELECT (t.r).f2 AS x FROM (SELECT ROW(1::int4, ROW('a'::text, 2::int4)) AS r) t")
        .unwrap();
    assert_eq!(
        without_field_refinements(col(&s, "x").pg_type.clone()),
        anon_record(vec![rf("f1", text()), rf("f2", int4())])
    );
}

#[test]
fn record_field_via_cte() {
    let db = setup();
    let s = db
        .analyze(
            "WITH ctes AS (SELECT ROW(1::int4, 'x'::text) AS r) \
             SELECT (r).f2 AS x FROM ctes",
        )
        .unwrap();
    assert_eq!(col(&s, "x").pg_type, text());
}

#[test]
fn lateral_subquery_consuming_outer_composite_field() {
    let db = setup();
    // LATERAL subquery sees outer composite and pulls a field via
    // indirection.
    let s = db
        .analyze(
            "SELECT u.id, t.city \
             FROM users u, LATERAL (SELECT (u.work).city AS city) t",
        )
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
    assert_eq!(col(&s, "city").pg_type, text());
}

#[test]
fn select_star_through_subquery_with_row_target() {
    let db = setup();
    // Whole subquery `SELECT *` from a derived table whose only column is a
    // ROW shape.
    let s = db
        .analyze("SELECT * FROM (SELECT ROW(1::int4, 'x'::text) AS r) t")
        .unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            anon_record(vec![rf("f1", int4()), rf("f2", text())]),
        )],
    );
}

// ── Type inference stress ────────────────────────────────────────────────────

#[test]
fn row_field_type_propagates_through_arithmetic_chain() {
    let db = setup();
    // Build a ROW with one numeric and one text element, dig the numeric
    // out, multiply by a column from another table — every step must keep
    // its type intact.
    // u.age is nullable, so the product is nullable.
    let s = db
        .analyze(
            "SELECT ((ROW(2::int4, 'tag'::text)).f1) * u.age AS scaled \
             FROM users u",
        )
        .unwrap();
    assert_cols(&s, vec![cn("scaled", int4())]);
}

#[test]
fn row_field_in_case_branch_drives_common_type() {
    let db = setup();
    // CASE picks `text` as the common type because both branches produce
    // text after the indirection.
    let s = db
        .analyze(
            "SELECT CASE WHEN u.id > 0 \
                THEN (ROW('hi'::text, u.id)).f1 \
                ELSE u.name \
             END AS msg \
             FROM users u",
        )
        .unwrap();
    assert_eq!(col(&s, "msg").pg_type, text());
}

#[test]
fn row_field_then_cast_chain() {
    let db = setup();
    // `(ROW(...)).f1::text` — element pulled, then cast — final type is
    // text regardless of the original int4.
    let s = db
        .analyze("SELECT (ROW(1::int4, 'x'::text)).f1::text AS s")
        .unwrap();
    assert_eq!(col(&s, "s").pg_type, text());
}

#[test]
fn row_in_array_subscript_index_position() {
    let db = setup();
    // Use a ROW field as an array subscript — drives an int4 goal on the
    // field through the indirection path.
    let mut db2 = db;
    db2.apply_sql("CREATE TABLE arrs (id BIGINT PRIMARY KEY, tags TEXT[] NOT NULL);")
        .unwrap();
    let s = db2
        .analyze("SELECT a.tags[(ROW(1::int4, 'x'::text)).f1] AS first FROM arrs a")
        .unwrap();
    assert_eq!(col(&s, "first").pg_type, text());
}

#[test]
fn row_inferred_through_lateral_join_chain() {
    let db = setup();
    // Outer `users` → LATERAL row builder → another LATERAL that consumes
    // the row's field. Each LATERAL re-walks the ROW shape forward.
    let s = db
        .analyze(
            "SELECT u.id, b.label \
             FROM users u, \
             LATERAL (SELECT ROW(u.id, u.name) AS r) a, \
             LATERAL (SELECT (a.r).f2 AS label) b",
        )
        .unwrap();
    assert_eq!(col(&s, "id").pg_type, int8());
    assert_eq!(col(&s, "label").pg_type, text());
}

#[test]
fn deeply_recursive_inferred_record_shape() {
    let db = setup();
    // Five-deep nesting of ROW(...) — every level must surface as
    // AnonymousRecord recursively.
    let s = db
        .analyze(
            "SELECT ROW( \
                 1::int4, \
                 ROW( \
                     2::int4, \
                     ROW( \
                         3::int4, \
                         ROW(4::int4, ROW(5::int4, 'leaf'::text)) \
                     ) \
                 ) \
             ) AS pyramid",
        )
        .unwrap();
    let py = &col(&s, "pyramid").pg_type;
    // Walk five levels of nesting and verify the leaf type.
    let mut cur = py;
    for _ in 0..4 {
        match cur {
            Type::AnonymousRecord { fields } => {
                assert_eq!(fields.len(), 2);
                cur = &fields[1].ty;
            }
            other => panic!("expected AnonymousRecord, got {other:?}"),
        }
    }
    match cur {
        Type::AnonymousRecord { fields } => {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].ty, int4());
            assert_eq!(fields[1].ty, text());
        }
        other => panic!("leaf should be AnonymousRecord, got {other:?}"),
    }
}

#[test]
fn row_field_drives_null_propagation() {
    let db = setup();
    // f2 is nullable inside the inferred shape because `u.age` is nullable.
    // Pulling it through `(...).f2` should flag the whole result nullable.
    let s = db
        .analyze("SELECT (ROW(u.id, u.age)).f2 AS x FROM users u")
        .unwrap();
    assert_cols(&s, vec![cn("x", int4())]);
}

#[test]
fn row_field_keeps_not_null_when_built_from_not_null_columns() {
    let db = setup();
    // u.id is NOT NULL; (ROW(u.id, u.name)).f1 must inherit that.
    let s = db
        .analyze("SELECT (ROW(u.id, u.name)).f1 AS k FROM users u")
        .unwrap();
    assert_cols(&s, vec![c("k", int8())]);
}

// ── Parameter inference stress ───────────────────────────────────────────────

#[test]
fn param_inside_row_pinned_by_eq_with_table_col() {
    let db = setup();
    // The pre-pass for record-record `=` walks element-wise: $p1 ↔ u.id
    // (int8), $p2 ↔ u.name (text).
    let s = db
        .analyze(
            "SELECT u.id FROM users u \
             WHERE ROW($p1, $p2) = ROW(u.id, u.name)",
        )
        .unwrap();
    assert_params(&s, vec![p(int8()), p(text())]);
}

#[test]
fn param_in_row_via_implicit_form_pinned() {
    let db = setup();
    // Same back-fill via the implicit `(a, b) = (c, d)` row form.
    let s = db
        .analyze("SELECT u.id FROM users u WHERE (u.id, u.name) = ($p1, $p2)")
        .unwrap();
    assert_params(&s, vec![p(int8()), p(text())]);
}

#[test]
fn param_used_in_row_then_indirected_picks_up_type() {
    let db = setup();
    // `(ROW($p1::int4, $p2::text)).f2 = u.name` — the param is typed by
    // the explicit cast inside ROW; then the indirection pulls `.f2`
    // (text). Equality with `u.name` (text) closes the loop.
    let s = db
        .analyze(
            "SELECT u.id FROM users u \
             WHERE (ROW($p1::int4, $p2::text)).f2 = u.name",
        )
        .unwrap();
    assert_params(&s, vec![p(int4()), p(text())]);
}

#[test]
fn param_inside_row_unconsumed_is_indeterminate() {
    // `(ROW($p1, 1::int4)).f2` — only `.f2` is consumed; $p1 (at f1) is
    // never re-bound. PG and the analyzer both reject with `could not
    // determine data type of parameter $1` because PG refuses to default
    // params inside ROW to text.
    let db = setup();
    assert_analyze_err!(
        db.analyze("SELECT (ROW($p1, 1::int4)).f2 + 1 AS n"),
        AnalyzeError::IndeterminateType(_),
        concat!(
            "could not determine data type of parameter $1 (`$p1`)\n",
            "  ╭────\n",
            "1 │ SELECT (ROW($p1, 1::int4)).f2 + 1 AS n\n",
            "  ·             ─┬─\n",
            "  ·              ╰─ type cannot be determined\n",
            "  ╰────\n",
            "  help: add an explicit cast to the parameter, e.g. `$p1::int4`\n",
        ),
    );
}

#[test]
fn param_inside_row_pinned_via_row_eq_row_back_fill() {
    // `ROW($1, u.name) = ROW(u.id, $2)` — both params live inside a ROW,
    // so the indeterminate-required marker fires for both. The ROW=ROW
    // pre-pass then back-fills each position from the peer's concrete
    // type ($1 → bigint from u.id, $2 → text from u.name), pinning them
    // before finalization.
    let db = setup();
    let s = db
        .analyze("SELECT u.id FROM users u WHERE ROW($p1, u.name) = ROW(u.id, $p2)")
        .unwrap();
    assert_eq!(s.params.len(), 2);
    assert_eq!(s.params[0].pg_type, int8());
    assert_eq!(s.params[1].pg_type, text());
}

#[test]
fn param_in_nested_row_compared_inferred_per_field() {
    // Nested ROW comparison: top-level ROW=ROW pre-pass pins $p1 from
    // u.id, but the inner ROW is treated as a single record column on
    // the LHS, so $p2/$p3 inside the inner ROW have no peer to infer
    // from. PG raises `could not determine data type of parameter $2`;
    // the analyzer mirrors that exact error.
    let db = setup();
    assert_analyze_err!(
        db.analyze(
            "SELECT u.id FROM users u \
             WHERE ROW(u.id, ROW(u.name, u.age)) = ROW($p1, ROW($p2, $p3))",
        ),
        AnalyzeError::IndeterminateType(_),
        concat!(
            "could not determine data type of parameter $2 (`$p2`)\n",
            "  ╭────\n",
            "1 │ SELECT u.id FROM users u WHERE ROW(u.id, ROW(u.name, u.age)) = ROW($p1, ROW($p2, $p3))\n",
            "  ·                                                                             ─┬─\n",
            "  ·                                                                              ╰─ type cannot be determined\n",
            "  ╰────\n",
            "  help: add an explicit cast to the parameter, e.g. `$p2::int4`\n",
        ),
    );
}

#[test]
fn param_array_constructor_of_rows() {
    let db = setup();
    // `ARRAY[ROW($p1, $p2), ROW($p3, $p4)]` — array of records. The
    // analyzer doesn't currently propagate per-position types across array
    // elements (anonymous records aren't unified element-wise), so all
    // params land at their default fallback. This pins the documented
    // behavior so a future improvement is detectable.
    let s = db
        .analyze("SELECT ARRAY[ROW($p1::int4, $p2::text), ROW($p3::int4, $p4::text)] AS rs")
        .unwrap();
    assert_eq!(s.params.len(), 4);
    assert_eq!(s.params[0].pg_type, int4());
    assert_eq!(s.params[1].pg_type, text());
    assert_eq!(s.params[2].pg_type, int4());
    assert_eq!(s.params[3].pg_type, text());
}

#[test]
fn param_in_row_comparison_with_subquery_outer_ref() {
    let db = setup();
    // ROW comparison inside a correlated subquery — outer column drives
    // type inference for the param via the row pre-pass.
    let s = db
        .analyze(
            "SELECT u.id FROM users u \
             WHERE EXISTS ( \
                 SELECT 1 FROM users u2 \
                 WHERE ROW(u2.id, u2.name) = ROW($p1, u.name) \
             )",
        )
        .unwrap();
    assert_params(&s, vec![p(int8())]);
}

#[test]
fn param_via_row_comparison_with_or_chain() {
    let db = setup();
    // Multiple ROW comparisons share a param across branches. Each
    // comparison pins types independently; conflicting goals would error.
    let s = db
        .analyze(
            "SELECT u.id FROM users u \
             WHERE ROW(u.id, u.name) = ROW($p1, 'a'::text) \
                OR ROW(u.id, u.age)  = ROW($p1, 0::int4)",
        )
        .unwrap();
    // Both branches pin $p1 to int8 (matching u.id).
    assert_params(&s, vec![p(int8())]);
}

// ── Invalid queries — analyzer must reject ───────────────────────────────────

#[test]
fn record_field_access_on_non_composite_errors() {
    let db = setup();
    // `(u.id).f1` — id is int8, not a record. PG: `column "f1" not found
    // in data type integer` / similar.
    assert_analyze_err!(
        db.analyze("SELECT (u.id).f1 FROM users u"),
        AnalyzeError::Unsupported(_),
        "column notation .f1 applied to type bigint, which is not a composite type",
    );
}

#[test]
fn unknown_field_on_inline_row_errors() {
    let db = setup();
    // ROW elements are named f1..fN. PG: `record column \"f99\" does not
    // exist`.
    assert_analyze_err!(
        db.analyze("SELECT (ROW(1, 2)).f99"),
        AnalyzeError::UndefinedColumn(_),
        "could not identify column \"f99\" in record data type",
    );
}

#[test]
fn unknown_field_on_composite_column_errors() {
    let db = setup();
    assert_analyze_err!(
        db.analyze("SELECT (u.work).inexistente FROM users u"),
        AnalyzeError::UndefinedColumn(_),
        "column \"inexistente\" not found in data type address",
    );
}

#[test]
fn star_on_unknown_alias_errors() {
    let db = setup();
    // `nope.*` references a relation not in scope.
    assert_analyze_err!(
        db.analyze("SELECT row_to_json(nope.*) FROM users u"),
        AnalyzeError::UndefinedTable(_),
        concat!(
            "missing FROM-clause entry for table \"nope\"\n",
            "  ╭────\n",
            "1 │ SELECT row_to_json(nope.*) FROM users u\n",
            "  ·                    ────\n",
            "  ╰────\n",
        ),
    );
}

#[test]
fn star_on_cte_resolves_to_anonymous_record() {
    let db = setup();
    // CTE-derived sources have no OID-backed composite type; `t.*` is
    // resolved as `pg_catalog.record` carrying the CTE's columns as the
    // inline record shape, mirroring PG's planning-time row composition.
    let s = db
        .analyze(
            "WITH t AS (SELECT id, name FROM users) \
             SELECT row_to_json(t.*) AS payload FROM t",
        )
        .unwrap();
    assert_eq!(col(&s, "payload").pg_type, json_ty());
}

#[test]
fn insert_composite_column_with_wrong_arity_errors() {
    let db = setup();
    // `address` has 3 fields; ROW(...) with 2 fields is a clear arity
    // mismatch and must be rejected at the assignment site, with PG's
    // DETAIL (coerce_record_to_complex) as the help.
    assert_analyze_err!(
        db.analyze(
            "INSERT INTO users (name, work) \
             VALUES ('n', ROW($p1, $p2)) RETURNING id"
        ),
        AnalyzeError::Invalid(_),
        concat!(
            "cannot cast type record to address\n",
            "  ╭────\n",
            "1 │ INSERT INTO users (name, work) VALUES ('n', ROW($p1, $p2)) RETURNING id\n",
            "  ·                                             ─┬─\n",
            "  ·                                              ╰─ record value\n",
            "  ╰────\n",
            "  help: Input has too few columns.\n",
        ),
    );
}

#[test]
fn update_composite_with_wrong_field_types_errors() {
    // `point2d.x` is FLOAT8 and there is no bool→float8 cast, so the
    // record→composite coercion fails as a whole, with PG's
    // coerce_record_to_complex wording (and its detail as the help).
    let db = setup();
    assert_analyze_err!(
        db.analyze("UPDATE points SET p = ROW(true, 1.0) WHERE id = 1"),
        AnalyzeError::Invalid(_),
        concat!(
            "cannot cast type record to point2d\n",
            "  ╭────\n",
            "1 │ UPDATE points SET p = ROW(true, 1.0) WHERE id = 1\n",
            "  ·                       ─┬─\n",
            "  ·                        ╰─ record value\n",
            "  ╰────\n",
            "  help: Cannot cast type boolean to double precision in column 1.\n",
        ),
    );
}

#[test]
fn nested_row_constructors_cast_to_nested_composites() {
    // coerce_record_to_complex coerces each field of a ROW(...) cast to its
    // field's type — a nested ROW(...) to a nested composite the same way
    // (regress/sql/rowtypes.sql: `row((3.3,4.4),(5.5,null))::quad`).
    let mut db = setup();
    db.apply_sql(
        "CREATE TYPE complex AS (r float8, i float8);
         CREATE TYPE quad AS (c1 complex, c2 complex);",
    )
    .unwrap();
    db.analyze("SELECT row((3.3,4.4),(5.5,null))::quad")
        .unwrap();
    db.analyze("SELECT row(1, row('s', 'c', 'z'))::company")
        .unwrap();
    db.analyze("SELECT (row('n', row('s', NULL, 'z'))::company).hq")
        .unwrap();
    db.analyze("UPDATE companies SET info = ROW('n', ROW('s', 'c', 'z')) WHERE id = 1")
        .unwrap();
    // A nested field that doesn't coerce fails the nested record's cast,
    // reported for the nested composite (no bool → float8; one field too
    // many).
    for sql in [
        "SELECT row((true, 4.4), (5.5, null))::quad",
        "SELECT row((3.3, 4.4, 5.5), (5.5, null))::quad",
    ] {
        let err = db.analyze(sql).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("cannot cast type record to complex"),
            "{sql}: {err}"
        );
    }
}

#[test]
fn update_composite_with_int_into_text_field_accepted() {
    // `address.zip` is TEXT and PG coerces any scalar to a string-category
    // target via its I/O functions in assignment context, so feeding an int4
    // composite field is valid (`UPDATE 0` with no matching rows). The analyzer
    // must match: this used to be wrongly rejected.
    let db = setup();
    let r = db.analyze("UPDATE users SET work = ROW('s'::text, 'c'::text, 1::int4) WHERE id = 1");
    assert!(
        r.is_ok(),
        "expected int→text field to be accepted, got: {r:?}"
    );
}

#[test]
fn row_constructor_in_arithmetic_errors() {
    let db = setup();
    // PG: `record + integer` is undefined.
    assert_analyze_err!(
        db.analyze("SELECT ROW(1, 2) + 1 AS bad"),
        AnalyzeError::UndefinedOperator(_),
        concat!(
            "operator does not exist: record + integer\n",
            "  ╭────\n",
            "1 │ SELECT ROW(1, 2) + 1 AS bad\n",
            "  ·                  ┬\n",
            "  ·                  ╰─ operator does not exist\n",
            "  ╰────\n",
            "  help: No operator matches the given name and argument types. You might need to add explicit type casts.\n",
        ),
    );
}

#[test]
fn record_in_jsonb_minus_op_errors() {
    let db = setup();
    // jsonb - record is undefined; jsonb_set / etc. take text, not record.
    assert_analyze_err!(
        db.analyze("SELECT '{}'::jsonb - ROW(1, 'x') AS bad"),
        AnalyzeError::UndefinedOperator(_),
        concat!(
            "operator does not exist: jsonb - record\n",
            "  ╭────\n",
            "1 │ SELECT '{}'::jsonb - ROW(1, 'x') AS bad\n",
            "  ·                    ┬\n",
            "  ·                    ╰─ operator does not exist\n",
            "  ╰────\n",
            "  help: No operator matches the given name and argument types. You might need to add explicit type casts.\n",
        ),
    );
}

#[test]
fn record_compared_to_scalar_errors() {
    let db = setup();
    // `record = int` has no operator. PG rejects with `operator does not exist`.
    assert_analyze_err!(
        db.analyze("SELECT u.id FROM users u WHERE ROW(u.id) = 1"),
        AnalyzeError::UndefinedOperator(_),
        concat!(
            "operator does not exist: record = integer\n",
            "  ╭────\n",
            "1 │ SELECT u.id FROM users u WHERE ROW(u.id) = 1\n",
            "  ·                                          ┬\n",
            "  ·                                          ╰─ operator does not exist\n",
            "  ╰────\n",
            "  help: No operator matches the given name and argument types. You might need to add explicit type casts.\n",
        ),
    );
}

#[test]
fn record_field_chain_on_scalar_errors() {
    let db = setup();
    // Scalar then composite-field access is invalid even when wrapped in
    // an extra parenthesis.
    assert_analyze_err!(
        db.analyze("SELECT ((u.id)).f1 FROM users u"),
        AnalyzeError::Unsupported(_),
        "column notation .f1 applied to type bigint, which is not a composite type",
    );
}

#[test]
fn select_star_qualifier_without_relation_errors() {
    let db = setup();
    // Bare `*` inside an expression has no qualifier — analyzer rejects.
    assert_analyze_err!(
        db.analyze("SELECT row_to_json(*) FROM users u"),
        AnalyzeError::UndefinedFunction(_),
        concat!(
            "function row_to_json() does not exist\n",
            "  ╭────\n",
            "1 │ SELECT row_to_json(*) FROM users u\n",
            "  ·        ─────┬─────\n",
            "  ·             ╰─ function does not exist\n",
            "  ╰────\n",
            "  help: No function matches the given name and argument types. You might need to add explicit type casts.\n",
            "  note: candidates are:\n",
            "          row_to_json(record)\n",
            "          row_to_json(record, boolean)\n",
        ),
    );
}

#[test]
fn duplicate_field_name_in_row_errors_on_indirection() {
    let db = setup();
    // ROW(...) names elements by position (f1, f2, …) so duplicates can't
    // arise — but a non-existent name must still error rather than match
    // partially.
    assert_analyze_err!(
        db.analyze("SELECT (ROW(1::int4, 'x'::text)).f3"),
        AnalyzeError::UndefinedColumn(_),
        "could not identify column \"f3\" in record data type",
    );
}

#[test]
fn row_to_json_with_no_args_errors() {
    let db = setup();
    // row_to_json requires exactly one argument.
    assert_analyze_err!(
        db.analyze("SELECT row_to_json()"),
        AnalyzeError::UndefinedFunction(_),
        concat!(
            "function row_to_json() does not exist\n",
            "  ╭────\n",
            "1 │ SELECT row_to_json()\n",
            "  ·        ─────┬─────\n",
            "  ·             ╰─ function does not exist\n",
            "  ╰────\n",
            "  help: No function matches the given name and argument types. You might need to add explicit type casts.\n",
            "  note: candidates are:\n",
            "          row_to_json(record)\n",
            "          row_to_json(record, boolean)\n",
        ),
    );
}

// ── Type::Composite — focused coverage ───────────────────────────────────────
//
// The tests below pin behavior the F1 refactor enabled: every site that
// surfaces a *named* composite (table row, CREATE TYPE, function return)
// must produce `Type::Composite { schema, name, fields, .. }` so the
// `pg_sanity` mirror's qualified-name compare passes and the macro's
// `[types]` override has a key to match against.

#[test]
fn cast_row_to_composite_lands_on_named_composite() {
    let db = setup();
    // `ROW(...)::address` carries the cast intent through inference and
    // surfaces the result as the named composite — not the anonymous
    // record from the bare ROW.
    let s = db
        .analyze("SELECT ROW('s'::text, 'c'::text, '0'::text)::address AS a")
        .unwrap();
    assert_eq!(
        col(&s, "a").pg_type,
        composite(
            "public",
            "address",
            vec![rf("street", text()), rf("city", text()), rf("zip", text())],
        ),
    );
    // The fields are the row's values: NULL where those are.
    let s = db
        .analyze("SELECT ROW('s'::text, NULL, '0'::text)::address AS a")
        .unwrap();
    assert_eq!(
        col(&s, "a").pg_type,
        composite(
            "public",
            "address",
            vec![rf("street", text()), rfn("city", text()), rf("zip", text())],
        ),
    );
}

#[test]
fn composite_param_cast_name_is_schema_qualified() {
    let db = setup();
    // The macro layer uses `cast_name()` to spell `::pg_catalog.foo` /
    // `::public.address` for the runtime parameter cast. A composite
    // parameter must produce a schema-qualified name (not None like
    // AnonymousRecord did, which broke `cast_name` for composite param
    // sites before the F1 split).
    let s = db
        .analyze("INSERT INTO users (name, work) VALUES ($p1, $p2) RETURNING id")
        .unwrap();
    assert_eq!(
        s.params[1].pg_type.cast_name().as_deref(),
        Some("public.address"),
    );
}

#[test]
fn composite_array_column_is_array_of_composite() {
    let mut db = setup();
    db.apply_sql(
        "CREATE TABLE locations (
             id    BIGINT PRIMARY KEY,
             addrs address[] NOT NULL
         );",
    )
    .unwrap();
    let s = db.analyze("SELECT addrs FROM locations").unwrap();
    let addrs = &col(&s, "addrs").pg_type;
    match addrs {
        Type::Array { element, .. } => assert_eq!(
            **element,
            composite(
                "public",
                "address",
                vec![
                    rfn("street", text()),
                    rfn("city", text()),
                    rfn("zip", text())
                ],
            ),
        ),
        other => panic!("expected Array<Composite>, got {other:?}"),
    }
}

#[test]
fn composite_join_preserves_named_identity_on_each_side() {
    let db = setup();
    // Joining two tables that each carry a composite column — both sides
    // must retain their named identity (not collapse to `record`).
    let s = db
        .analyze(
            "SELECT u.work, c.info \
             FROM users u INNER JOIN companies c ON u.id = c.id",
        )
        .unwrap();
    assert_eq!(
        col(&s, "work").pg_type,
        composite(
            "public",
            "address",
            vec![
                rfn("street", text()),
                rfn("city", text()),
                rfn("zip", text())
            ],
        ),
    );
    match &col(&s, "info").pg_type {
        Type::Composite { schema, name, .. } => {
            assert_eq!(schema, "public");
            assert_eq!(name, "company");
        }
        other => panic!("expected Composite public.company, got {other:?}"),
    }
}

#[test]
fn composite_is_not_null_resolves_to_bool() {
    let db = setup();
    // Composite columns participate in IS NULL / IS NOT NULL just like
    // scalars; the predicate types as bool with no surprise about the
    // composite shape.
    let s = db
        .analyze("SELECT u.id FROM users u WHERE u.home IS NOT NULL")
        .unwrap();
    assert_cols(&s, vec![c("id", int8())]);
}

#[test]
fn composite_coalesce_unifies_to_named_composite() {
    let db = setup();
    // `COALESCE(home, work)` — both arms are `address`, the result keeps
    // the composite identity. `home` is nullable, `work` is NOT NULL →
    // COALESCE result is NOT NULL.
    let s = db
        .analyze("SELECT COALESCE(u.home, u.work) AS addr FROM users u")
        .unwrap();
    let addr_col = col(&s, "addr");
    match &addr_col.pg_type {
        Type::Composite { schema, name, .. } => {
            assert_eq!(schema, "public");
            assert_eq!(name, "address");
        }
        other => panic!("expected Composite public.address, got {other:?}"),
    }
    assert!(!addr_col.nullable);
}

#[test]
fn composite_distinct_preserves_named_identity() {
    let db = setup();
    let s = db
        .analyze("SELECT DISTINCT u.work AS addr FROM users u")
        .unwrap();
    match &col(&s, "addr").pg_type {
        Type::Composite { schema, name, .. } => {
            assert_eq!(schema, "public");
            assert_eq!(name, "address");
        }
        other => panic!("expected Composite, got {other:?}"),
    }
}

#[test]
fn composite_function_return_lands_as_named_composite() {
    let mut db = setup();
    db.apply_sql(
        "CREATE FUNCTION default_address() RETURNS address AS $$
             SELECT ROW('main', 'sp', '00000')::address
         $$ LANGUAGE SQL;",
    )
    .unwrap();
    let s = db.analyze("SELECT default_address() AS a").unwrap();
    match &col(&s, "a").pg_type {
        Type::Composite { schema, name, .. } => {
            assert_eq!(schema, "public");
            assert_eq!(name, "address");
        }
        other => panic!("expected Composite public.address, got {other:?}"),
    }
}

#[test]
fn composite_propagated_through_subquery_keeps_identity() {
    let db = setup();
    let s = db
        .analyze("SELECT t.work AS addr FROM (SELECT id, work FROM users) t")
        .unwrap();
    match &col(&s, "addr").pg_type {
        Type::Composite { schema, name, .. } => {
            assert_eq!(schema, "public");
            assert_eq!(name, "address");
        }
        other => panic!("expected Composite public.address, got {other:?}"),
    }
}

#[test]
fn composite_on_collate_is_rejected() {
    // Composite types are non-collatable; PG: `collations are not
    // supported by type address`. The analyzer mirrors the wording.
    let db = setup();
    assert_analyze_err!(
        db.analyze("SELECT u.work COLLATE \"C\" FROM users u"),
        AnalyzeError::Invalid(_),
        concat!(
            "collations are not supported by type address\n",
            "  ╭────\n",
            "1 │ SELECT u.work COLLATE \"C\" FROM users u\n",
            "  ·        ───┬──\n",
            "  ·           ╰─ this is address, not a collatable type\n",
            "  ╰────\n",
        ),
    );
}

#[test]
fn cast_scalar_to_composite_rejected() {
    // PG rejects casting a scalar to a composite type — there's no I/O or
    // structural path: `cannot cast type numeric to point2d`. The analyzer used
    // to allow any composite cast target.
    let db = setup();
    assert_analyze_err!(
        db.analyze("SELECT (3.14)::point2d AS c"),
        AnalyzeError::Invalid(_),
        concat!(
            "cannot cast type numeric to point2d\n",
            "  ╭────\n",
            "1 │ SELECT (3.14)::point2d AS c\n",
            "  ·         ──┬─\n",
            "  ·           ╰─ this is numeric\n",
            "  ╰────\n",
        ),
    );
}

#[test]
fn cast_record_and_text_to_composite_accepted() {
    // Guard against over-rejection: `ROW(...)::composite` (record source) and
    // `text::composite` (I/O) are both valid.
    let db = setup();
    assert!(db.analyze("SELECT ROW(1.0, 2.0)::point2d AS c").is_ok());
    assert!(db.analyze("SELECT ('(1,2)'::text)::point2d AS c").is_ok());
}

// ── Row comparisons (make_row_comparison_op / make_row_distinct_op) ────────

#[test]
fn row_comparisons_resolve_each_column_pair() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql("CREATE TABLE t (n int NOT NULL, s text NOT NULL, ni int);")
        .unwrap();
    for (sql, msg) in [
        (
            "SELECT (n, s) = (1, 2) FROM t",
            "operator does not exist: text = integer",
        ),
        (
            "SELECT (n, s) < (1, 2) FROM t",
            "operator does not exist: text < integer",
        ),
        (
            "SELECT (n, s) IS DISTINCT FROM (1, 2) FROM t",
            "operator does not exist: text = integer",
        ),
        (
            "SELECT (n, s) IN ((1, 2)) FROM t",
            "operator does not exist: text = integer",
        ),
        (
            "SELECT ROW(n, n) ~ ROW(1, 2) FROM t",
            "operator does not exist: integer ~ integer",
        ),
    ] {
        assert_err_prefix!(db.analyze(sql), AnalyzeError::UndefinedOperator(_), msg);
    }
    assert_err_prefix!(
        db.analyze("SELECT ROW(n, n) + ROW(1, 2) FROM t"),
        AnalyzeError::DatatypeMismatch(_),
        "row comparison operator must yield type boolean, not type integer"
    );
    assert_err_prefix!(
        db.analyze("SELECT ROW() = ROW()"),
        AnalyzeError::Invalid(_),
        "cannot compare rows of zero length"
    );
    assert_err_prefix!(
        db.analyze("SELECT ROW(1, 2) = ROW(1)"),
        AnalyzeError::SyntaxError(_),
        "unequal number of entries in row expressions"
    );
    // Untyped elements are typed by their peer column.
    for sql in [
        "SELECT (n, s) = ($a, $b) AS r FROM t",
        "SELECT (n, s) IN (($a, 'x'), (2, $b)) AS r FROM t",
        "SELECT (n, s) IS DISTINCT FROM ($a, $b) AS r FROM t",
    ] {
        let q = db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let got: Vec<_> = q.params.iter().map(|p| p.pg_type.clone()).collect();
        assert_eq!(got, vec![int4(), text()], "{sql}");
    }
}

#[test]
fn row_equals_any_array_of_rows() {
    // ARRAY[ROW(…)] is record[] (`_record`, category P) — still a true array.
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql("CREATE TABLE t (n int NOT NULL, ni int);")
        .unwrap();
    let s = db
        .analyze("SELECT ROW(n, ni) = ANY(ARRAY[ROW(1, 2)]) AS a FROM t")
        .unwrap();
    assert_eq!(s.columns[0].pg_type, bool_ty());
}

// ── (composite).* expansion (ExpandIndirectionStar) ─────────────────────────

#[test]
fn composite_star_expands_to_its_fields() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TYPE comp AS (a int, b varchar(3));
         CREATE TABLE tc (id int PRIMARY KEY, cc comp NOT NULL, nm text NOT NULL);",
    )
    .unwrap();
    for sql in ["SELECT (cc).* FROM tc", "SELECT (tc.cc).* FROM tc"] {
        let s = db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_cols(&s, vec![cn("a", int4()), cn("b", varchar_n(3))]);
    }
    // A row built for the type has its values' nullability.
    let s = db.analyze("SELECT (ROW(1, 'x')::comp).*").unwrap();
    assert_cols(&s, vec![c("a", int4()), c("b", varchar_n(3))]);
    // A whole-row reference expands to the table's own columns.
    let s = db.analyze("SELECT (t).* FROM tc t").unwrap();
    let names: Vec<_> = s.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "cc", "nm"]);
    assert_eq!(s.columns[0].pg_type, int4());
    assert_err_prefix!(
        db.analyze("SELECT (nm).* FROM tc"),
        AnalyzeError::WrongObjectType(_),
        "type text is not composite"
    );
    for sql in [
        "SELECT (cc).* = 1 FROM tc",
        "SELECT id FROM tc WHERE (cc).* IS NULL",
    ] {
        assert_err_prefix!(
            db.analyze(sql),
            AnalyzeError::Invalid(_),
            "row expansion via \"*\" is not supported here"
        );
    }
}

// ── Functional notation for column access: `col(rel)` ───────────────────────

#[test]
fn functional_notation_projects_a_column() {
    // ParseFuncOrColumn: a one-argument call on a composite value with a
    // field of that name is the column projection `(arg).field`.
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id int PRIMARY KEY, x int NOT NULL, s text NOT NULL, n numeric(5,2));
         CREATE FUNCTION f_out(IN a int, OUT x int, OUT y text) AS $$ SELECT a, a::text $$ LANGUAGE sql;
         CREATE TYPE comp AS (a int, b text);",
    )
    .unwrap();
    let s = db
        .analyze(
            "SELECT x(t) AS a, s(t) AS b, x(f_out(1)) AS c, a(ROW(1,'x')::comp) AS d, \
             n(t) AS e, x(t.*) AS f FROM t",
        )
        .unwrap();
    assert_cols(
        &s,
        vec![
            c("a", int4()),
            c("b", text()),
            cn("c", int4()),
            c("d", int4()),
            cn("e", numeric_ps(5, 2)),
            c("f", int4()),
        ],
    );
    // No such field (or a qualified name): an ordinary function lookup.
    for (sql, msg) in [
        (
            "SELECT nosuch(t) FROM t",
            "function nosuch(t) does not exist",
        ),
        (
            "SELECT public.x(t) FROM t",
            "function public.x(t) does not exist",
        ),
    ] {
        assert_err_prefix!(db.analyze(sql), AnalyzeError::UndefinedFunction(_), msg);
    }
    db.analyze("SELECT count(t) AS c FROM t").unwrap();
}

#[test]
fn unknown_field_of_an_anonymous_record_is_not_coercible() {
    // PG's coerce_type converts an `unknown` literal or parameter, but not a
    // field selected from a ROW over one: any implicit coercion of it fails
    // to prepare (XX000). Using it where no coercion happens, or casting it
    // explicitly, works.
    let db = PgCatalog::new().unwrap();
    for sql in [
        "SELECT (ROW(1, 'x')).*",
        "SELECT (ROW(1, 'x')).f2",
        "SELECT (ROW('a', 'x')).f1",
        "SELECT (r).* FROM (SELECT ROW(1, 'x') AS r) s",
        "SELECT 1 AS b WHERE (ROW(1, 'x')).f2 = 'x'",
        "SELECT length((ROW(1, 'x')).f2) AS c",
        "SELECT CASE WHEN true THEN (ROW(1, 'x')).f2 END AS f",
        "SELECT count(*) AS g FROM (SELECT (ROW(1, 'x')).f2) s",
    ] {
        let err = db.analyze(sql).unwrap_err();
        assert!(
            matches!(err, AnalyzeError::PgInternalError(_)),
            "{sql}: {err:?}"
        );
        assert!(
            err.to_string()
                .starts_with("failed to find conversion function from unknown to text"),
            "{sql}: {err}"
        );
    }
    for sql in [
        "SELECT (ROW(1, 'x')).f1",
        "SELECT (ROW(1, 'x'::text)).*",
        "SELECT (ROW(1, 'x')).f2 IS NULL AS a",
        "SELECT (ROW(1, 'x')).f2::text AS d",
        "SELECT pg_typeof((ROW(1, 'x')).f2) AS e",
        "SELECT (r).f1 FROM (SELECT ROW(1, 'x') AS r) s",
    ] {
        db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// The field is an `unknown` value like any other that is no literal: a
/// set operation's arm or an INSERT's SELECT keeps it unresolved, and an
/// assignment or explicit cast converts it to a string type only.
#[test]
fn unknown_field_of_an_anonymous_record_converts_to_a_string_type_only() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql("CREATE TABLE t (a int, b text);").unwrap();
    for sql in [
        "SELECT (ROW(1, 'x')).f2 AS a UNION SELECT 'y'",
        "INSERT INTO t (b) SELECT (ROW(1, 'x')).f2",
        "INSERT INTO t (b) VALUES ((ROW(1, 'x')).f2)",
        "INSERT INTO t (a, b) SELECT (ROW(1, 'x')).*",
        "UPDATE t SET b = (ROW(1, 'x')).f2",
        "SELECT (ROW(1, 'x')).f2::varchar AS a",
    ] {
        db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for (sql, target) in [
        ("SELECT (ROW(1, 'x')).f2::int AS a", "integer"),
        ("UPDATE t SET a = (ROW(1, 'x')).f2", "integer"),
        ("INSERT INTO t (a) SELECT (ROW(1, 'x')).f2", "integer"),
        ("SELECT * FROM (SELECT (ROW(1, 'x')).*) s", "text"),
    ] {
        let message = format!("failed to find conversion function from unknown to {target}");
        assert_err_prefix!(db.analyze(sql), AnalyzeError::PgInternalError(_), &message);
    }
}

#[test]
fn whole_row_of_null_extended_side_is_nullable() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id int PRIMARY KEY);
         CREATE TABLE u (id int NOT NULL, x text);",
    )
    .unwrap();
    let s = db
        .analyze("SELECT u, row_to_json(u.*) AS j FROM t LEFT JOIN u ON false")
        .unwrap();
    assert_cols(
        &s,
        vec![
            cn(
                "u",
                composite("public", "u", vec![rf("id", int4()), rfn("x", text())]),
            ),
            cn("j", json_ty()),
        ],
    );
}

/// `transformExpressionList` expands star arguments of `ROW(...)`:
/// `ROW(t.*)` is `ROW(t.id, t.name, …)` and `ROW((c).*)` has one field per
/// field of `c` — not a one-field record holding the whole row.
#[test]
fn row_constructor_expands_star_arguments() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL, n INT, arr INT[], j JSONB,
                         v VARCHAR(10), num NUMERIC(10,2) NOT NULL DEFAULT 0);
         CREATE TYPE comp AS (a INT, b TEXT);
         CREATE TABLE tc (id INT PRIMARY KEY, c comp);",
    )
    .unwrap();
    let s = db.analyze("SELECT (ROW(t.*)).f2 AS x FROM t").unwrap();
    assert_cols(&s, vec![c("x", text())]);
    let s = db.analyze("SELECT (ROW(t.*, 1)).f8 AS x FROM t").unwrap();
    assert_cols(&s, vec![c("x", int4())]);
    let s = db
        .analyze("SELECT (ROW(public.t.*)).f1 AS x FROM t")
        .unwrap();
    assert_cols(&s, vec![c("x", int4())]);
    let s = db.analyze("SELECT ROW(t.*)::t AS x FROM t").unwrap();
    assert!(matches!(&s.columns[0].pg_type, Type::Composite { name, .. } if name == "t"));
    let s = db
        .analyze(
            "SELECT ROW(t.*) = ROW(1, 'a', 1, '{}'::int[], '{}'::jsonb, 'x'::varchar, 1.0) AS x \
             FROM t",
        )
        .unwrap();
    assert_cols(&s, vec![cn("x", bool_ty())]);
    let s = db
        .analyze("SELECT (ROW((tc.c).*)).f2 AS x FROM tc")
        .unwrap();
    assert_cols(&s, vec![cn("x", text())]);
    assert_err_prefix!(
        db.analyze("SELECT ROW(nosuch.*) FROM t"),
        AnalyzeError::UndefinedTable(_),
        "missing FROM-clause entry for table \"nosuch\""
    );
}

/// can_coerce_type relates composites only through `record`, the string
/// types (I/O) and inheritance (`typeInheritsFrom`): a row of one table or
/// type cannot be cast to an unrelated composite, while a child table's
/// row casts to its parent's.
#[test]
fn composite_casts_between_unrelated_types_are_rejected() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE u (id INT PRIMARY KEY, tid INT NOT NULL, x TEXT);
         CREATE TYPE comp AS (a INT, b TEXT);
         CREATE TABLE parent (id INT);
         CREATE TABLE child (extra TEXT) INHERITS (parent);",
    )
    .unwrap();
    assert_err_prefix!(
        db.analyze("SELECT (u.*)::t FROM u"),
        AnalyzeError::Invalid(_),
        "cannot cast type u to t"
    );
    assert_err_prefix!(
        db.analyze("SELECT ('(1,a)'::comp)::t"),
        AnalyzeError::Invalid(_),
        "cannot cast type comp to t"
    );
    let s = db
        .analyze("SELECT (child.*)::parent AS p FROM child")
        .unwrap();
    assert!(matches!(&s.columns[0].pg_type, Type::Composite { name, .. } if name == "parent"));
    db.analyze("SELECT (t.*)::text, 'x'::text::comp FROM t")
        .unwrap();
}

/// can_coerce_type relabels a row type to the row type of a table its
/// table inherits from, or to the type of its typed table, on assignment
/// as anywhere — but not an array of it, nor a row of an unrelated table.
#[test]
fn child_rowtype_assigns_to_a_parent_rowtype_column() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE p (a int, b text);
         CREATE TABLE c (extra int) INHERITS (p);
         CREATE TABLE dst (r p);
         CREATE TABLE dsta (r p[]);
         CREATE TABLE u (a int, b text);
         CREATE TYPE pt AS (a int, b text);
         CREATE TABLE o OF pt;
         CREATE TABLE dst2 (r pt);",
    )
    .unwrap();
    let s = db
        .analyze("INSERT INTO dst (r) SELECT c FROM c RETURNING r")
        .unwrap();
    assert!(matches!(&s.columns[0].pg_type, Type::Composite { name, .. } if name == "p"));
    for sql in [
        "INSERT INTO dst (r) VALUES (ROW(1, 'x', 2)::c)",
        "UPDATE dst SET r = c FROM c",
        "SELECT c::p FROM c",
        "SELECT p2 FROM p p2",
        "INSERT INTO dst2 (r) SELECT o FROM o",
    ] {
        db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for (sql, msg) in [
        (
            "INSERT INTO dst (r) SELECT u FROM u",
            "column \"r\" is of type p but expression is of type u",
        ),
        (
            "INSERT INTO dsta (r) SELECT ARRAY[c] FROM c",
            "column \"r\" is of type p[] but expression is of type c[]",
        ),
        (
            "INSERT INTO dst (r) SELECT o FROM o",
            "column \"r\" is of type p but expression is of type o",
        ),
        (
            "INSERT INTO dst2 (r) SELECT p FROM p",
            "column \"r\" is of type pt but expression is of type p",
        ),
    ] {
        assert_err_prefix!(db.analyze(sql), AnalyzeError::Invalid(_), msg);
    }
}

/// coerce_type leaves a composite value cast to `record` as it is, so the
/// column keeps the composite type (and its fields stay selectable).
#[test]
fn composite_cast_to_record_keeps_its_type() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql("CREATE TYPE comp AS (a INT, b TEXT); CREATE TABLE ct (cs comp[]);")
        .unwrap();
    let s = db
        .analyze("SELECT '(1,a)'::comp::record AS b, ('(1,a)'::comp::record).a AS a")
        .unwrap();
    assert!(matches!(&s.columns[0].pg_type, Type::Composite { name, .. } if name == "comp"));
    assert_eq!(s.columns[1].pg_type, int4());
    // An array of composites cast to `record[]` likewise — except an
    // `ARRAY[...]` constructor, which is built against the target's element
    // type directly.
    let s = db
        .analyze("SELECT cs::record[] AS b, ARRAY['(1,a)'::comp]::record[] AS c FROM ct")
        .unwrap();
    assert!(matches!(&s.columns[0].pg_type,
        Type::Array { element, .. } if matches!(&**element, Type::Composite { name, .. } if name == "comp")));
}

/// Selecting a field of a `record` whose shape is unknown (a `RETURNS
/// record` function called without a column definition list) is PG's
/// `could not identify column` (42703), not a "not a composite type" error.
#[test]
fn field_of_opaque_record_function_is_unidentified_column() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql("CREATE FUNCTION f_rec() RETURNS record LANGUAGE sql AS $$ SELECT 1, 'a' $$;")
        .unwrap();
    assert_err_prefix!(
        db.analyze("SELECT (f_rec()).a"),
        AnalyzeError::UndefinedColumn(_),
        "could not identify column \"a\" in record data type"
    );
}

/// A field of a record-typed scalar subquery has no known row shape at
/// parse time: `could not identify column … in record data type`.
#[test]
fn field_of_record_subquery_is_unidentified_column() {
    let db = PgCatalog::new().unwrap();
    for sql in [
        "SELECT (SELECT (1, 2)).f1",
        "SELECT (SELECT ROW(1, 'a')).f2",
    ] {
        assert_err_prefix!(
            db.analyze(sql),
            AnalyzeError::UndefinedColumn(_),
            "could not identify column"
        );
    }
}

// ── Field nullability of a table's row type ──────────────────────────────────

/// A table whose row type is used as a value: `holder.r` holds `rt` values,
/// which PostgreSQL accepts with any field NULL (`ROW(NULL, NULL)::rt`) —
/// a composite type's fields carry no NOT NULL of their own.
fn row_type_setup() -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TABLE rt (a INT NOT NULL, b TEXT);
         CREATE TABLE holder (id INT PRIMARY KEY, r rt NOT NULL);",
    )
    .unwrap();
    db
}

#[test]
fn field_of_a_row_type_value_is_nullable() {
    let db = row_type_setup();
    // `rt.a` is NOT NULL in the table, not in a value of type `rt`.
    let s = db.analyze("SELECT (r).a AS a FROM holder").unwrap();
    assert_cols(&s, vec![cn("a", int4())]);
    let s = db.analyze("SELECT (ROW(NULL, 'x')::rt).a AS a").unwrap();
    assert_cols(&s, vec![cn("a", int4())]);
    // Expanding the value, or returning it whole, is no different.
    let s = db.analyze("SELECT (h.r).* FROM holder h").unwrap();
    assert_cols(&s, vec![cn("a", int4()), cn("b", text())]);
    let s = db.analyze("SELECT r FROM holder").unwrap();
    assert_cols(
        &s,
        vec![c(
            "r",
            composite("public", "rt", vec![rfn("a", int4()), rfn("b", text())]),
        )],
    );
}

#[test]
fn field_of_a_row_read_from_its_table_keeps_not_null() {
    let db = row_type_setup();
    // A whole-row reference reads stored rows, whose `a` can't be NULL —
    // also once passed through a subquery.
    let s = db.analyze("SELECT (t).a AS a FROM rt t").unwrap();
    assert_cols(&s, vec![c("a", int4())]);
    let s = db
        .analyze("SELECT (s.rec).a AS a FROM (SELECT t AS rec FROM rt t) s")
        .unwrap();
    assert_cols(&s, vec![c("a", int4())]);
    let s = db.analyze("SELECT t FROM rt t").unwrap();
    assert_cols(
        &s,
        vec![c(
            "t",
            composite("public", "rt", vec![rf("a", int4()), rfn("b", text())]),
        )],
    );
    // The row of an outer join's nullable side is NULL as a whole; its
    // fields still follow the table.
    let s = db
        .analyze("SELECT t FROM holder h LEFT JOIN rt t ON false")
        .unwrap();
    assert_cols(
        &s,
        vec![cn(
            "t",
            composite("public", "rt", vec![rf("a", int4()), rfn("b", text())]),
        )],
    );
}

// ── Composite literals ───────────────────────────────────────────────────────

#[test]
fn composite_literal_is_parsed_like_record_in() {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql("CREATE TYPE trio AS (a int, b text, c varchar(2));")
        .unwrap();
    // Empty fields are NULL; quotes, doubled quotes and backslashes; the
    // varchar field's excess spaces are dropped.
    for ok in [
        "(1,a,b)",
        "(,,)",
        " ( 1 ,a,b) ",
        r#"("1","a,b","c")"#,
        r#"(1,"a""b",c)"#,
        r"(1,a\,b,c)",
        r#"(1,a,"bc   ")"#,
    ] {
        db.analyze(&format!("SELECT '{ok}'::trio AS v")).unwrap();
    }
    for (bad, msg) in [
        (
            "1.5e3",
            r#"malformed record literal: "1.5e3" (Missing left parenthesis.)"#,
        ),
        ("()", r#"malformed record literal: "()" (Too few columns.)"#),
        (
            "(1,a,b,c)",
            r#"malformed record literal: "(1,a,b,c)" (Too many columns.)"#,
        ),
        (
            "(1,a,b) x",
            r#"malformed record literal: "(1,a,b) x" (Junk after right parenthesis.)"#,
        ),
        (
            "(1,a,b",
            r#"malformed record literal: "(1,a,b" (Unexpected end of input.)"#,
        ),
        // A field is its column type's input.
        ("(x,a,b)", r#"invalid input syntax for type integer: "x""#),
        ("(1,a,bcd)", "value too long for type character varying(2)"),
    ] {
        assert_err_prefix!(
            db.analyze(&format!("SELECT '{bad}'::trio AS v")),
            AnalyzeError::InvalidLiteral(_),
            msg
        );
    }
}

/// The schema of the `coerce_record_to_complex` tests below.
fn record_cast_setup() -> PgCatalog {
    let mut db = PgCatalog::new().unwrap();
    db.apply_sql(
        "CREATE TYPE c AS (a int, b text);
         CREATE TYPE c3 AS (a int, b text, d int);
         CREATE TYPE cn AS (a int, n c);
         CREATE DOMAIN cd AS c;
         CREATE TABLE t (x int, y text);
         CREATE TABLE tc (id int, v c);
         CREATE FUNCTION fc(c) RETURNS int LANGUAGE sql AS 'SELECT ($1).a';
         CREATE PROCEDURE pc(c) LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION fr() RETURNS record LANGUAGE sql AS 'SELECT 1, ''x''::text';",
    )
    .unwrap();
    db
}

/// `coerce_record_to_complex` error with PG's DETAIL, carried as the help.
fn assert_record_cast_err(db: &PgCatalog, sql: &str, message: &str, detail: Option<&str>) {
    let err = db.analyze(sql).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, AnalyzeError::Invalid(_)) && msg.starts_with(message),
        "{sql}: expected {message:?}, got {msg:?}"
    );
    match detail {
        Some(d) => assert!(msg.contains(&format!("help: {d}")), "{sql}: {msg}"),
        None => assert!(!msg.contains("help:"), "{sql}: {msg}"),
    }
}

/// A whole-row reference to a FROM entry without a row type of its own (a
/// subquery, CTE, VALUES list, join, function with a column list) is a
/// `record` that `coerce_record_to_complex` takes apart: `expandNSItemVars`
/// lists its columns, each coerced to the composite's field — the cast
/// builds a row of the composite, never NULL, whose fields are NULL where
/// the columns are.
#[test]
fn whole_row_of_a_derived_relation_casts_to_a_composite() {
    let db = record_cast_setup();
    let ty = |fields| composite("public", "c", fields);
    for sql in [
        "SELECT s::c AS r FROM (SELECT 1 AS a, 'x' AS b) s",
        "SELECT CAST(s AS c) AS r FROM (SELECT 1 AS a, 'x' AS b) s",
        "SELECT (s.*)::c AS r FROM (SELECT 1 AS a, 'x' AS b) s",
        "WITH w AS (SELECT 1 AS a, 'x' AS b) SELECT w::c AS r FROM w",
        "SELECT v::c AS r FROM (VALUES (1, 'x')) v",
        "SELECT v::c AS r FROM (VALUES (1, 'x')) v(p, q)",
        "SELECT j::c AS r FROM ((SELECT 1 AS a) x CROSS JOIN (SELECT 'x' AS b) y) j",
    ] {
        let s = db.analyze(sql).unwrap();
        assert_cols(&s, vec![c("r", ty(vec![rf("a", int4()), rf("b", text())]))]);
    }
    // An outer query's entry.
    db.analyze("SELECT (SELECT s::c) AS r FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
    // Explicit context: integer → text (and text → integer, checked by the
    // input function when it runs) through I/O.
    let s = db
        .analyze("SELECT s::c AS r FROM (SELECT 1 AS a, 2 AS b) s")
        .unwrap();
    assert_cols(&s, vec![c("r", ty(vec![rf("a", int4()), rf("b", text())]))]);
    db.analyze("SELECT s::c AS r FROM (SELECT 'x'::text AS a, 'y' AS b) s")
        .unwrap();
    // Fields keep their columns' nullability: a NULL column, a column
    // of an outer join's nullable side.
    let s = db
        .analyze("SELECT (s::c).a, (s::c).b FROM (SELECT 1 AS a, NULL AS b) s")
        .unwrap();
    assert_cols(&s, vec![c("a", int4()), cn("b", text())]);
    let s = db
        .analyze(
            "SELECT s::c AS r, (s::c).a FROM (SELECT 1) q \
             LEFT JOIN (SELECT 1 AS a, 'x' AS b) s ON false",
        )
        .unwrap();
    assert_cols(
        &s,
        vec![
            c("r", ty(vec![rfn("a", int4()), rfn("b", text())])),
            cn("a", int4()),
        ],
    );
    let s = db
        .analyze(
            "SELECT (j::c).a, (j::c).b \
             FROM ((SELECT 1 AS a) x LEFT JOIN (SELECT 'x'::text AS b) y ON false) j",
        )
        .unwrap();
    assert_cols(&s, vec![c("a", int4()), cn("b", text())]);
    // A domain over the composite; a function with a column list; a
    // nested whole row inside a row constructor.
    db.analyze("SELECT s::cd FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
    db.analyze("SELECT f::c FROM json_to_record('{\"a\":1,\"b\":\"x\"}') AS f(a int, b text)")
        .unwrap();
    db.analyze("SELECT f::c FROM ROWS FROM (generate_series(1, 2), generate_series(1, 2)) f")
        .unwrap();
    let s = db
        .analyze("SELECT (ROW(1, s)::cn).n AS n FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
    assert!(!s.columns[0].nullable);
    // Through I/O, to a string type; a record stays a record.
    db.analyze("SELECT s::text FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
    db.analyze("SELECT s::record FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
}

/// What `coerce_record_to_complex` rejects, as PG words it: a column
/// count that differs (`Input has too few / too many columns.`), a column
/// with no coercion to its field in the record's context, a column holding
/// a row (a Var, not a whole row: no detail), and any other `record` —
/// which is no row it can take apart.
#[test]
fn whole_row_cast_to_a_composite_checks_its_columns() {
    let db = record_cast_setup();
    let err = |sql: &str, target: &str, detail: Option<&str>| {
        assert_record_cast_err(
            &db,
            sql,
            &format!("cannot cast type record to {target}"),
            detail,
        )
    };
    let few = Some("Input has too few columns.");
    let many = Some("Input has too many columns.");
    err("SELECT s::c3 FROM (SELECT 1 AS a, 'x' AS b) s", "c3", few);
    err("SELECT s::c FROM (SELECT 1 AS a) s", "c", few);
    err("SELECT s::cd FROM (SELECT 1 AS a) s", "cd", few);
    err(
        "SELECT s::c FROM (SELECT 1 AS a, 'x' AS b, 3 AS d) s",
        "c",
        many,
    );
    err(
        "SELECT s::c FROM (SELECT now() AS a, 'x' AS b) s",
        "c",
        Some("Cannot cast type timestamp with time zone to integer in column 1."),
    );
    err(
        "SELECT s::cn FROM (SELECT 1 AS a, ROW(1, 'x') AS n) s",
        "c",
        None,
    );
    // Row constructors report the same details.
    err("SELECT ROW(1)::c", "c", few);
    err("SELECT ROW(1, 'x', 3)::c", "c", many);
    err(
        "SELECT ROW(now(), 'x')::c",
        "c",
        Some("Cannot cast type timestamp with time zone to integer in column 1."),
    );
    err(
        "SELECT ROW(s)::c FROM (SELECT 1 AS a, 'x' AS b) s",
        "c",
        Some("Cannot cast type record to integer in column 1."),
    );
    // A record that is no ROW(...) nor a whole-row reference.
    for sql in [
        "SELECT fr()::c",
        "SELECT (CASE WHEN true THEN ROW(1, 'x') END)::c",
        "SELECT COALESCE(s, ROW(1, 'x'))::c FROM (SELECT 1 AS a, 'x' AS b) s",
        "SELECT (SELECT q FROM (SELECT 1, 'x') q)::c",
        "SELECT x::c FROM (SELECT s FROM (SELECT 1 AS a, 'x' AS b) s) x(x)",
    ] {
        err(sql, "c", None);
    }
    // can_coerce_type has no other target for `record` than a composite,
    // `record` itself, (I/O) the string types and the polymorphic
    // pseudo-types a `record` is consistent with — not the array, enum and
    // range ones, nor a non-polymorphic pseudo-type.
    for (sql, target) in [
        ("SELECT s::int FROM (SELECT 1 AS a, 'x' AS b) s", "integer"),
        ("SELECT s::c[] FROM (SELECT 1 AS a, 'x' AS b) s", "c[]"),
        ("SELECT ROW(1)::json", "json"),
        ("SELECT ROW(1)::\"char\"", "\"char\""),
        ("SELECT ROW(1)::record[]", "record[]"),
        ("SELECT s::anyarray FROM (SELECT 1 AS a) s", "anyarray"),
        ("SELECT ROW(1)::anyenum", "anyenum"),
        ("SELECT ROW(1)::anyrange", "anyrange"),
        ("SELECT ROW(1)::anymultirange", "anymultirange"),
        ("SELECT ROW(1)::anycompatiblearray", "anycompatiblearray"),
        ("SELECT ROW(1)::anycompatiblerange", "anycompatiblerange"),
        ("SELECT ROW(1)::cstring", "cstring"),
        ("SELECT ROW(1)::void", "void"),
        ("SELECT ROW(1)::trigger", "trigger"),
    ] {
        err(sql, target, None);
    }
    db.analyze("SELECT ROW(1)::name").unwrap();
    for sql in [
        "SELECT ROW(1)::anyelement",
        "SELECT s::anyelement FROM (SELECT 1 AS a) s",
        "SELECT ROW(1)::anynonarray",
        "SELECT s::anycompatible FROM (SELECT 1 AS a) s",
        "SELECT ROW(1)::anycompatiblenonarray",
    ] {
        let info = db.analyze(sql).unwrap();
        assert!(
            matches!(info.columns[0].pg_type, Type::AnonymousRecord { .. }),
            "{sql}: {:?}",
            info.columns[0].pg_type
        );
    }
    // A function returning a scalar, a table's row type: no record.
    assert_err_prefix!(
        db.analyze("SELECT f::c FROM generate_series(1, 2) f"),
        AnalyzeError::Invalid(_),
        "cannot cast type integer to c"
    );
    assert_err_prefix!(
        db.analyze("SELECT t::c FROM t"),
        AnalyzeError::Invalid(_),
        "cannot cast type t to c"
    );
}

/// A whole row assigned to a composite column or passed for a composite
/// parameter is coerced the same way — in the assignment, resp. implicit,
/// context. An INSERT ... SELECT's outputs are Vars of its subquery, so a
/// `record` one never coerces.
#[test]
fn whole_row_record_coerces_where_a_composite_is_expected() {
    let db = record_cast_setup();
    db.analyze("UPDATE tc SET v = s FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
    // integer → text is an assignment cast (I/O to a string type).
    db.analyze("UPDATE tc SET v = s FROM (SELECT 1 AS a, 2 AS b) s")
        .unwrap();
    assert_record_cast_err(
        &db,
        "UPDATE tc SET v = s FROM (SELECT 'x'::text AS a, 'x' AS b) s",
        "cannot cast type record to c",
        Some("Cannot cast type text to integer in column 1."),
    );
    assert_record_cast_err(
        &db,
        "UPDATE tc SET v = s FROM (SELECT 1 AS a) s",
        "cannot cast type record to c",
        Some("Input has too few columns."),
    );
    let s = db
        .analyze("SELECT fc(s) AS r FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
    assert_eq!(s.columns[0].pg_type, int4());
    db.analyze("SELECT fc(s) FROM (SELECT 1::int2 AS a, 'x'::varchar AS b) s")
        .unwrap();
    db.analyze("CALL pc(ROW(1, 'x'))").unwrap();
    for (sql, detail) in [
        (
            "SELECT fc(s) FROM (SELECT 1 AS a) s",
            "Input has too few columns.",
        ),
        (
            "SELECT fc(s) FROM (SELECT 1 AS a, 2 AS b) s",
            "Cannot cast type integer to text in column 2.",
        ),
        (
            "SELECT fc(ROW(1, 2))",
            "Cannot cast type integer to text in column 2.",
        ),
        (
            "CALL pc(ROW(1, 2))",
            "Cannot cast type integer to text in column 2.",
        ),
        ("CALL pc(ROW(1))", "Input has too few columns."),
    ] {
        assert_record_cast_err(&db, sql, "cannot cast type record to c", Some(detail));
    }
    for sql in [
        "INSERT INTO tc (v) SELECT s FROM (SELECT 1 AS a, 'x' AS b) s",
        "INSERT INTO tc (v) SELECT ROW(1, 'x')",
        "INSERT INTO tc (v) VALUES ((SELECT s FROM (SELECT 1 AS a, 'x' AS b) s))",
    ] {
        assert_record_cast_err(&db, sql, "cannot cast type record to c", None);
    }
    db.analyze("INSERT INTO tc (v) SELECT s::c FROM (SELECT 1 AS a, 'x' AS b) s")
        .unwrap();
    db.analyze("INSERT INTO tc (v) VALUES (ROW(1, 'x')), (ROW(2, 'y'))")
        .unwrap();
}

/// An `ARRAY[…]` cast to an array of a composite coerces each element to
/// the composite explicitly (transformArrayExpr): a `record` element goes
/// through `coerce_record_to_complex`, which checks its column count and
/// each field's coercion — an `unknown` value that is no literal reaches a
/// string field only.
#[test]
fn array_of_records_cast_to_a_composite_array_coerces_each_row() {
    let db = record_cast_setup();
    for sql in [
        "SELECT ARRAY[ROW(1, 'x')]::c[] AS r",
        "SELECT ARRAY[ROW(1, 'x'), ROW(2, 'y')]::c[] AS r",
        // Explicit context: boolean → integer, integer → text (I/O).
        "SELECT ARRAY[ROW(true, 'x')]::c[] AS r",
        "SELECT ARRAY[ROW(1, 2)]::c[] AS r",
        "SELECT ARRAY[ROW(1, y::unknown)]::c[] AS r FROM t",
        "SELECT ARRAY[s]::c[] AS r FROM (SELECT 1 AS a, 'x' AS b) s",
        "SELECT ARRAY[ARRAY[ROW(1, 'x')]]::c[] AS r",
        "SELECT ARRAY[ROW(1, 'x')]::cd[] AS r",
    ] {
        let s = db.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(s.columns.len(), 1, "{sql}");
    }
    let s = db.analyze("SELECT ARRAY[ROW(1, 'x')]::c[] AS r").unwrap();
    match &s.columns[0].pg_type {
        Type::Array { element, .. } => assert!(
            matches!(&**element, Type::Composite { name, .. } if name == "c"),
            "{element:?}"
        ),
        other => panic!("expected an array of c, got {other:?}"),
    }
    // A parameter in a field takes the field's type.
    let s = db.analyze("SELECT ARRAY[ROW($1, 'x')]::c[] AS r").unwrap();
    assert_eq!(s.params[0].pg_type, int4());
    let few = Some("Input has too few columns.");
    for (sql, target, detail) in [
        ("SELECT ARRAY[ROW(1)]::c[]", "c", few),
        (
            "SELECT ARRAY[ROW(1, 'x', 'y')]::c[]",
            "c",
            Some("Input has too many columns."),
        ),
        ("SELECT ARRAY[ROW(1, 'x'), ROW(2)]::c[]", "c", few),
        (
            "SELECT ARRAY[ROW(current_date, 'x')]::c[]",
            "c",
            Some("Cannot cast type date to integer in column 1."),
        ),
        ("SELECT ARRAY[ROW(1)]::cd[]", "cd", few),
        ("SELECT ARRAY[ARRAY[ROW(1)]]::c[]", "c", few),
        ("SELECT ARRAY[s]::c[] FROM (SELECT 1 AS a) s", "c", few),
        ("SELECT ARRAY[fr()]::c[]", "c", None),
    ] {
        assert_record_cast_err(
            &db,
            sql,
            &format!("cannot cast type record to {target}"),
            detail,
        );
    }
    for sql in [
        "SELECT ARRAY[ROW(y::unknown, 'x')]::c[] FROM t",
        "SELECT ARRAY[ROW(y::unknown)]::c[] FROM t",
        "SELECT ARRAY[ROW((ROW('x')).f1, 'y')]::c[]",
        "SELECT ARRAY[ARRAY[ROW(y::unknown, 'x')]]::c[] FROM t",
    ] {
        assert_err_prefix!(
            db.analyze(sql),
            AnalyzeError::PgInternalError(_),
            "failed to find conversion function from unknown to integer"
        );
    }
}

/// `coerce_record_to_complex` replaces the whole row with its columns, so
/// the grouped-column check sees those: `GROUP BY s.a, s.b` covers `s::c`,
/// `GROUP BY s` (the whole row) doesn't — unless `s` names the output
/// column `s::c` itself (findTargetlistEntrySQL92: no input column is
/// called `s`). A grouping set leaving the columns out makes the fields
/// NULL.
#[test]
fn whole_row_cast_to_a_composite_groups_by_its_columns() {
    let db = record_cast_setup();
    db.analyze("SELECT s::c FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s.a, s.b")
        .unwrap();
    db.analyze("SELECT fc(s) FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s.a, s.b")
        .unwrap();
    db.analyze(
        "SELECT j::c FROM ((SELECT 1 AS a) x CROSS JOIN (SELECT 'x' AS b) y) j \
         GROUP BY j.a, j.b",
    )
    .unwrap();
    let ungrouped = |sql: &str, column: &str| {
        assert_err_prefix!(
            db.analyze(sql),
            AnalyzeError::GroupingError(_),
            &format!(
                "column \"{column}\" must appear in the GROUP BY clause or be used in an \
                 aggregate function"
            )
        );
    };
    ungrouped(
        "SELECT s::c FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s.a",
        "s.b",
    );
    ungrouped(
        "SELECT s::c AS z FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s",
        "s.a",
    );
    ungrouped(
        "SELECT fc(s) FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s",
        "s.a",
    );
    ungrouped(
        "SELECT row_to_json(s), s::c FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s.a, s.b",
        "s.*",
    );
    ungrouped(
        "SELECT j::c FROM ((SELECT 1 AS a) x CROSS JOIN (SELECT 'x' AS b) y) j GROUP BY j.a",
        "y.b",
    );
    assert_err_prefix!(
        db.analyze("SELECT (SELECT s::c) FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s.a"),
        AnalyzeError::GroupingError(_),
        "subquery uses ungrouped column \"s.b\" from outer query"
    );
    // `GROUP BY s` names the output column `s` (the cast) here.
    db.analyze("SELECT s::c FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY s")
        .unwrap();
    let s = db
        .analyze("SELECT s::c AS r, (s::c).a FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY ROLLUP (r)")
        .unwrap();
    assert_cols(
        &s,
        vec![
            cn(
                "r",
                composite("public", "c", vec![rf("a", int4()), rf("b", text())]),
            ),
            cn("a", int4()),
        ],
    );
    let s = db
        .analyze(
            "SELECT (s::c).a, (s::c).b FROM (SELECT 1 AS a, 'x' AS b) s \
             GROUP BY ROLLUP (s.a, s.b)",
        )
        .unwrap();
    assert_cols(&s, vec![cn("a", int4()), cn("b", text())]);
}

/// findTargetlistEntrySQL92: a bare GROUP BY / ORDER BY name that is no
/// input column matches an output column by its resname — an alias, or
/// the name FigureColname gives an unaliased entry (`upper`, `s`,
/// `?column?`). A grouping set leaving it out makes it NULL, a whole-row
/// reference included.
#[test]
fn group_by_matches_an_implicit_output_column_name() {
    let db = record_cast_setup();
    let s = db
        .analyze("SELECT upper(y) AS u0, upper(y) FROM t GROUP BY upper")
        .unwrap();
    assert_cols(&s, vec![cn("u0", text()), cn("upper", text())]);
    let s = db
        .analyze("SELECT upper('a') FROM t GROUP BY ROLLUP (upper)")
        .unwrap();
    assert_cols(&s, vec![cn("upper", text())]);
    db.analyze("SELECT x + 1 FROM t GROUP BY \"?column?\"")
        .unwrap();
    db.analyze("SELECT upper(y) FROM t ORDER BY upper").unwrap();
    // An input column wins over an output column of the same name.
    assert_err_prefix!(
        db.analyze("SELECT y AS x, x FROM t GROUP BY x"),
        AnalyzeError::GroupingError(_),
        "column \"t.y\" must appear in the GROUP BY clause"
    );
    for sql in [
        "SELECT s FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY ROLLUP (s)",
        "SELECT s::text AS s FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY ROLLUP (s)",
        "SELECT s AS z FROM (SELECT 1 AS a, 'x' AS b) s GROUP BY ROLLUP (z)",
    ] {
        let s = db.analyze(sql).unwrap();
        assert!(s.columns[0].nullable, "{sql}");
    }
}
