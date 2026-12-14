# `unvalidated_constraint`

A constraint left `NOT VALID` at the end of the migrations.

| Category | Level | Applies to | Fix |
|---|---|---|---|
| suspicious | warning | migrations (final schema) | — |

## Example

```sql
-- migrations/0001_init.sql
CREATE TABLE posts (id bigint PRIMARY KEY, title text NOT NULL);

-- migrations/0002_title_check.sql
ALTER TABLE posts ADD CONSTRAINT posts_title_not_empty CHECK (title <> '') NOT VALID;
```

```
warning[suspicious/unvalidated_constraint]: constraint posts_title_not_empty on table public.posts is NOT VALID: typedpg doesn't rely on it until it is validated
   ╭─[migrations/0002_title_check.sql:1:1]
 1 │ ALTER TABLE posts ADD CONSTRAINT posts_title_not_empty CHECK (title <> '') NOT VALID;
   · ──────────────────────────────────────────────────────────────────────────────────
   ╰────
  help: ALTER TABLE public.posts VALIDATE CONSTRAINT posts_title_not_empty; VALIDATE CONSTRAINT takes a SHARE UPDATE EXCLUSIVE lock, which doesn't block reads or writes
```

## Why

`NOT VALID` skips the scan of existing rows, so rows stored before the
constraint may break it. typedpg therefore does not rely on a `NOT VALID`
constraint — for nullability, for foreign-key joins, or for any proof over
stored rows — until a `VALIDATE CONSTRAINT` has checked those rows. A
constraint that is never validated quietly buys no inference, which is
usually not what its author meant.

Validating in a later migration (or after a `COMMIT`) is cheap:
`VALIDATE CONSTRAINT` takes a `SHARE UPDATE EXCLUSIVE` lock, which does
not block reads or writes. In the same transaction as the `ADD
CONSTRAINT … NOT VALID` it would instead run under that statement's lock
(see [`validate_constraint_blocking`](validate_constraint_blocking.md)).

Deferrable constraints are not reported: they are checked at COMMIT by
design, and typedpg never relies on them for inference either.

## Reported when

An enforced `CHECK`, foreign key or `NOT NULL` constraint created by the
migrations is still `NOT VALID` after the last one. A partition's or
inheritance child's clone is validated with its parent, so only the
constraint as written is reported, once. `NOT ENFORCED` constraints are
never validated and say nothing, so they are not reported.

A domain's `CHECK` added `NOT VALID` (`ALTER DOMAIN … ADD CONSTRAINT … NOT
VALID`) is reported too, as `constraint dc on domain public.dnn is NOT
VALID`. Its help gives the two ways out that the `ALTER DOMAIN` finding
of [`add_constraint_scan`](add_constraint_scan.md) gives: `ALTER DOMAIN …
VALIDATE CONSTRAINT` checks every column of the domain under a `SHARE`
lock, which blocks writes to their tables, so run it while they are small,
or put the `CHECK` on each column instead.

A later `VALIDATE CONSTRAINT` — in the same file after a `COMMIT`, or in
a later migration — clears the finding.

## Not reported

- A constraint validated by the end of the migrations.
- A domain's constraint written in `CREATE DOMAIN`, added without `NOT
  VALID`, or a domain's `NOT NULL`.
- A constraint created on a new table: PostgreSQL validates those as it
  creates them.
- Migrations already deployed (unchanged from `--previous-deployment`):
  their schema findings are still placed on the creating statement, with
  the fix named as a new migration.

## Configuration

```toml
# Cargo.toml
[package.metadata.typedpg.lint]
unvalidated_constraint = "error"   # error | warning | info | off
```
```json
// typedpg.config.json
{ "lint": { "unvalidatedConstraint": "error" } }
```

Allow one statement with
`-- typedpg-lint: allow(unvalidated_constraint)` before it in the
migration. See [Configuring rules](README.md#configuring-rules).

## Related

- [`validate_constraint_blocking`](validate_constraint_blocking.md):
  validating in the transaction that added the constraint.
- [`add_constraint_scan`](add_constraint_scan.md): why to split `NOT
  VALID` and `VALIDATE`.
- [`set_not_null_scan`](set_not_null_scan.md): the same split proves a
  column `NOT NULL`.
