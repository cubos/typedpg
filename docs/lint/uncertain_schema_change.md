# `uncertain_schema_change`

A migration statement whose effect typedpg can't follow: a `DO` block, a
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
- default privileges, routine definitions, trigger states, custom settings;
- the whole schema, when the code may run a statement of unknown kind
  (`EXECUTE m.db_role`): then later queries are checked against a schema the
  database may not have.

## Reported when

- A statement in a new migration leaves typedpg less certain of the schema
  than before it: a `DO` block, a `CALL`, or a `SELECT f()` of a PL/pgSQL
  function the migrations created, whose body loops over rows, branches on
  them, or `EXECUTE`s a string built from them.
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
