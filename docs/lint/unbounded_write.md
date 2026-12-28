# `unbounded_write`

An `UPDATE` or `DELETE` without a `WHERE` clause or with one that is always
true, or a `MERGE … ON true` that writes every matched row.

| Category | Level | Applies to | Fix |
|---|---|---|---|
| suspicious | warning | queries | — |

## Example

```sql
CREATE TABLE users (id bigint PRIMARY KEY, deleted_at timestamptz);
CREATE TABLE posts (id bigint PRIMARY KEY, user_id bigint REFERENCES users);

UPDATE users SET deleted_at = now();
WITH gone AS (DELETE FROM posts RETURNING id) SELECT count(*) AS n FROM gone;
DELETE FROM posts WHERE id = id;
```

```
warning[suspicious/unbounded_write]: UPDATE without WHERE changes every row of users
   ╭─[queries.sql:2:1]
 2 │ UPDATE users SET deleted_at = now();
   · ────────────
   ╰────
  help: add a WHERE clause, or allow it with -- typedpg-lint: allow(unbounded_write)

warning[suspicious/unbounded_write]: DELETE without WHERE removes every row of posts
   ╭─[queries.sql:4:15]
 4 │ WITH gone AS (DELETE FROM posts RETURNING id) SELECT count(*) AS n FROM gone;
   ·               ─────────────────
   ╰────
  help: add a WHERE clause, or allow it with -- typedpg-lint: allow(unbounded_write)

warning[suspicious/unbounded_write]: `id` is compared with itself and is never NULL here: DELETE with an always-true WHERE removes every row of posts
   ╭─[queries.sql:6:19]
 6 │ DELETE FROM posts WHERE id = id;
   ·                   ─────────────
   ╰────
  help: fix the condition; to write every row on purpose, allow it with -- typedpg-lint: allow(unbounded_write)
```

## Why

Writing every row is almost always a lost or forgotten condition, and the
damage is done in one statement. Requiring an allow comment makes the rare
deliberate case visible in review.

## Reported when

Any `UPDATE` or `DELETE` without `WHERE`, including one inside a CTE, on a
table that may hold more than one row.

One whose whole `WHERE` is always true, as
[`constant_condition`](constant_condition.md) proves it: an expression of
constants (`WHERE true`, `WHERE 1 = 1`), `id = id` on a column that is never
`NULL`, a comparison a `CHECK` constraint decides. `constant_condition`
doesn't report it again.

With a `FROM` or a `USING`, the statement writes the rows that have a match in
it — every row, as soon as each joined table has one — and the message says so.

A `MERGE` with the literal `ON true` whose `WHEN MATCHED` clauses
write every row they get: they end with an `UPDATE` or `DELETE` without an
`AND` condition, and no conditional clause before it is `DO NOTHING` (PG
runs, for each row, the first clause whose condition holds). Each source
row matches every target row (`MERGE ON true changes every row of users`).
With one source row — a "settings" `MERGE` fed by a parameter — it writes
the whole table silently; with several, PostgreSQL fails at run time. Its
`WHEN NOT MATCHED [BY SOURCE]` clauses are not read.

## Not reported

- Any other `WHERE`, including `WHERE CURRENT OF` and a join's
  condition (`DELETE … USING … WHERE a.id = b.id`). An always-true argument of an `AND` among others is
  [`constant_condition`](constant_condition.md)'s.
- A table that provably holds at most one row, written without `WHERE` by
  design: a primary key or unique key whose every column is `NOT NULL` and
  fixed to one value by a validated `CHECK` (`id boolean PRIMARY KEY CHECK
  (id)`, `id int PRIMARY KEY CHECK (id = 1)`), on a plain table with no
  inheritance children, or on a partitioned table (its primary key covers
  every partition, and so does its `CHECK`), with no rewrite rules.
- `UPDATE ONLY` / `DELETE FROM ONLY` a partitioned table: its parent has no
  rows of its own, so the statement writes none. `ONLY` a plain inheritance
  parent is still reported.
- A `MERGE` matching on anything but `ON true`, or whose `WHEN MATCHED`
  clauses may leave a row alone (all of them conditional, or a `DO
  NOTHING`); the same exceptions as `UPDATE` for its target.
- `TRUNCATE`, `INSERT … ON CONFLICT DO UPDATE`.
- Migrations.

## Configuration

```toml
# Cargo.toml
[package.metadata.typedpg.lint]
unbounded_write = "warning"   # error | warning | info | off
```
```json
// typedpg.config.json
{ "lint": { "unboundedWrite": "warning" } }
```

Write every row on purpose with `-- typedpg-lint: allow(unbounded_write)` in
the query's text. See [Configuring rules](README.md#configuring-rules).

## Related

- [`constant_condition`](constant_condition.md): any other condition that is
  always or never true.
- [`self_assignment`](self_assignment.md): `SET a = a`.
