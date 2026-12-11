# `uncertain_schema_change`

A migration statement whose effect on privileges, memberships, roles or
owners typedpg can't follow: a `DO` block, a
procedure, or a PL/pgSQL function a `SELECT` calls, that loops over a
table's rows or runs an `EXECUTE` of a computed string.

| Category | Level | Applies to | Fix |
|---|---|---|---|
| suspicious | warning | migrations | — |

## Example

```sql
-- migrations/0001_init.sql
CREATE TABLE machines (id bigint PRIMARY KEY, db_role text);
CREATE ROLE old_group NOLOGIN;
GRANT SELECT ON machines TO old_group;

-- migrations/0002_groups.sql
CREATE ROLE new_group NOLOGIN;
DO $$
DECLARE
  grant_ record;
BEGIN
  FOR grant_ IN
    SELECT c.oid::regclass::text AS object, a.privilege_type AS privilege
      FROM pg_class AS c, aclexplode(c.relacl) AS a
     WHERE a.grantee = 'old_group'::regrole
  LOOP
    EXECUTE format('GRANT %s ON %s TO new_group', grant_.privilege, grant_.object);
  END LOOP;
END
$$;
DO $$
DECLARE
  m record;
BEGIN
  FOR m IN SELECT db_role FROM machines WHERE db_role IS NOT NULL LOOP
    EXECUTE format('GRANT new_group TO %I', m.db_role);
  END LOOP;
END
$$;
```

```
warning[suspicious/uncertain_schema_change]: typedpg can't follow what this DO block does: new_group may have been granted privileges; from here on role checks (`roles`, `sql!(role = …)`) assume the most permissive outcome, so they no longer catch a missing grant or membership of these roles
   ╭─[migrations/0002_groups.sql:2:1]
 2 │ DO $$
   · ─────
 3 │ DECLARE
   · ───────
 4 │   grant_ record;
   · ────────────────
   · …
   ╰────
  help: rewrite it as plain statements typedpg can follow: grant the privileges explicitly (`GRANT … ON ALL TABLES IN SCHEMA … TO new_group`, or one `GRANT … ON <table> TO new_group` per table) instead of building them in a loop. If this migration has already run, edit the file to the equivalent statements and record it without running it: `cargo typedpg migrate accept 0002_groups` (`npx typedpg migrate accept 0002_groups`)

warning[suspicious/uncertain_schema_change]: typedpg can't follow what this DO block does: any role may have been made a member of new_group; from here on role checks (`roles`, `sql!(role = …)`) assume the most permissive outcome, so they no longer catch a missing grant or membership of these roles
    ╭─[migrations/0002_groups.sql:15:1]
 15 │ DO $$
    · ─────
 16 │ DECLARE
    · ───────
 17 │   m record;
    · ───────────
    · …
    ╰────
   help: rewrite it as plain statements typedpg can follow: name the members (`GRANT new_group TO role_a, role_b`) instead of granting to roles read from a table. If this migration has already run, edit the file to the equivalent statements and record it without running it: `cargo typedpg migrate accept 0002_groups` (`npx typedpg migrate accept 0002_groups`)
```

The same migration, written out:

```sql
-- migrations/0002_groups.sql
CREATE ROLE new_group NOLOGIN;
GRANT SELECT ON machines TO new_group;
GRANT new_group TO machine_a, machine_b;
```

If `0002_groups.sql` already ran in production, replace it with statements
equivalent to what it did there, and record the edit without running it:
`cargo typedpg migrate accept 0002_groups` (Rust) or
`npx typedpg migrate accept 0002_groups` (TypeScript). Without that, the
runner reports the edited file as drift.

## Why

typedpg builds the schema by interpreting the migrations, without a
database. Code whose effect depends on what the database holds when it runs
— the rows of `machines`, the grants in `pg_class.relacl` — can't be
interpreted: typedpg records what it *may* have changed instead, and every
later check reads the widest possibility. After the first block above,
`new_group` may hold any privilege; after the second, any role may be a
member of `new_group`. So a query that `other_role` may not run passes the
role check (`roles`, `sql!(role = …)`) anyway, silently, for every table in
the schema.

The message names what became uncertain:

- privileges granted to or revoked from a role (or any role);
- memberships granted or revoked;
- roles created, altered or dropped; owners changed;
- default privileges, trigger states, custom settings, row-level security
  turned on or off.

Code that may change the schema's *structure* — create, alter or drop
tables, columns, types, indexes, routines, triggers, policies, extensions,
or run a statement of a kind typedpg can't tell (`EXECUTE m.db_role`) — is
not a finding: the migration fails, as it does for `cargo typedpg` and
`sql!`, with the same advice to rewrite it as plain statements:

```
typedpg can't follow what this DO block does to the schema: it may create, alter or drop tables, types, routines, triggers or other objects, or run statements of a kind typedpg can't tell. Rewrite it as plain statements typedpg can follow; if this migration has already run, rewrite it equivalently and record it without running it: `cargo typedpg migrate accept 0002_groups` (`npx typedpg migrate accept 0002_groups`)
```

Code that commonly hits it: PostGIS `AddGeometryColumn(…)` or
`postgis_extensions_upgrade()` called from a migration; `pgmq.create(q)`
called once per row of a query (a top-level `SELECT pgmq.create('orders')`
is followed); a temporary table that outlives its transaction (one created
`ON COMMIT DROP` is fine, but a later statement of the same transaction
naming a relation without a schema fails, since it may mean that table);
an event trigger that creates objects on every new table — from it on,
every DDL statement fails. Statements that leave the structure alone pass:
`SET CONSTRAINTS`, `ALTER TABLE … SET (…)` / `RESET (…)`, `ALTER SEQUENCE … RESTART`, `REPACK` without an index, `REINDEX`, `DROP TABLE
IF EXISTS pg_temp.…`, writes, `TRUNCATE`, `REFRESH MATERIALIZED VIEW`.
Rewrite the code as the plain statements it runs (the `ALTER TABLE … ADD
COLUMN` `AddGeometryColumn` makes, one `SELECT pgmq.create('…')` per
queue). A C function that runs SQL itself (`dblink_exec`) is not seen.

## Reported when

- A statement in a new migration leaves typedpg less certain of the
  privileges, memberships, roles or owners than before it: a `DO` block, a
  `CALL`, a `SELECT` or a write whose code (a function called per row, a
  trigger, an event trigger) loops over rows, branches on them, or
  `EXECUTE`s a string built from them.
- Once per statement, naming only what it adds: a second block that may
  change the same thing is not reported again.
## Not reported

- Code typedpg follows: an `IF` on a known condition, an `EXECUTE` of a
  constant or a `format()` of known values, a loop over a fixed list.
- Migrations unchanged since `--previous-deployment` or matched by `ignore`,
  and `extra_migrations`.

## Configuration

```toml
# Cargo.toml
[package.metadata.typedpg.lint]
uncertain_schema_change = "error"   # error | warning | info | off
```
```json
// typedpg.config.json
{ "lint": { "uncertainSchemaChange": "error" } }
```

Allow one statement with `-- typedpg-lint: allow(uncertain_schema_change)`
before it in the migration file; the role checks still assume the widest
possibility after it. See [Configuring rules](README.md#configuring-rules).

## Related

- [`security_definer_without_search_path`](security_definer_without_search_path.md):
  another way a routine escapes the privileges the schema states.
