# `attach_partition_scan`

`ATTACH PARTITION` that scans the table being attached because its
constraints don't imply the partition bound, or that scans the default
partition.

| Category | Level | Applies to | Fix |
|---|---|---|---|
| locking | warning | migrations | — |

## Example

```sql
-- migrations/0001_init.sql
CREATE TABLE measurements (id bigint PRIMARY KEY, taken_at timestamptz NOT NULL) PARTITION BY RANGE (id);
CREATE TABLE measurements_1 PARTITION OF measurements FOR VALUES FROM (0) TO (1000);
CREATE TABLE measurements_2 (id bigint PRIMARY KEY, taken_at timestamptz NOT NULL);

-- migrations/0002_attach.sql
ALTER TABLE measurements ATTACH PARTITION measurements_2 FOR VALUES FROM (1000) TO (2000);
```

```
warning[locking/attach_partition_scan]: ATTACH PARTITION scans every row of public.measurements_2 under an ACCESS EXCLUSIVE lock to check it fits the partition bound
   ╭─[migrations/0002_attach.sql:1:1]
 1 │ ALTER TABLE measurements ATTACH PARTITION measurements_2 FOR VALUES FROM (1000) TO (2000);
   · ─────────────────────────────────────────────────────────────────────────────────────────
   ╰────
  help: first add a CHECK constraint on public.measurements_2 that implies the bound, with NOT NULL on the key columns (NOT VALID, then VALIDATE CONSTRAINT in an earlier migration): PostgreSQL then skips the scan
```

The statement also gets a [`lock_without_timeout`](lock_without_timeout.md)
finding. The fix (`id` is already `NOT NULL` as the primary key):

```sql
-- migrations/0002_bound_check.sql
SET LOCAL lock_timeout = '5s';
ALTER TABLE measurements_2 ADD CONSTRAINT measurements_2_bound CHECK (id >= 1000 AND id < 2000) NOT VALID;

-- migrations/0003_validate_bound.sql
ALTER TABLE measurements_2 VALIDATE CONSTRAINT measurements_2_bound;

-- migrations/0004_attach.sql
SET LOCAL lock_timeout = '5s';
ALTER TABLE measurements ATTACH PARTITION measurements_2 FOR VALUES FROM (1000) TO (2000);
ALTER TABLE measurements_2 DROP CONSTRAINT measurements_2_bound;
```

## Why

PostgreSQL must check that every row of the attached table fits the bound,
and reads the whole table under `ACCESS EXCLUSIVE` unless the table's own
constraints already prove it. Loading a table and then attaching it is the
usual way to add a partition, so the scan hits exactly the large tables.

## Reported when

`CREATE TABLE … PARTITION OF` with a bound scans the default partition the
same way, and is reported when the partitioned table has one whose
constraints don't exclude the new bound (below).

The attached table was created by an earlier migration file, and its
validated `CHECK` and `NOT NULL` constraints don't imply the partition
constraint:

- A range bound `FROM (1000) TO (2000)` on `id` needs `id >= 1000`,
  `id < 2000` and `id IS NOT NULL`; a list bound `IN ('eu', 'br')` needs
  `region IN ('eu', 'br')` and `region IS NOT NULL`. When the parent is
  itself a partition, its bound is required too.
- A `CHECK` passes on `NULL`, so it doesn't prove `IS NOT NULL`: the key
  needs `NOT NULL`, or the `CHECK` must say `id IS NOT NULL` itself.
- Implied: `CHECK (id >= 1000 AND id < 2000)`, `CHECK (id BETWEEN 1000 AND
  1999)`, `CHECK (id IN (1000, 1001))`, a narrower range,
  `CHECK (NOT (id < 1000 OR id >= 2000))`, `CHECK (id::integer >= 1000 AND
  id::integer < 2000)` on an `integer` column, `CHECK (id::d_int >= 1000
  …)` with `CREATE DOMAIN d_int AS integer` (no constraint),
  `CHECK (t.id >= 1000 …)` on table `t`, `CHECK (id >= +1000 AND id < 500 *
  4)`, `CHECK (n >= 999.5 + 0.5 …)` on a `numeric` column. Not implied:
  `CHECK (id > 0)`, a `NOT VALID` check, `CHECK (id::numeric >= 1000 …)` or
  `CHECK (id::bigint >= 1000 …)` on an `integer` column, a cast to a domain
  with a `CHECK` or `NOT NULL`, `CHECK (id >= 1000.0 + 0 …)` on an
  `integer` column.
- Comparisons (`<`, `<=`, `=`, `<>`, `>=`, `>`), `IN`, `= ANY (ARRAY[…])`
  and `BETWEEN`, combined with `AND` / `OR` / `NOT`, count; anything else
  proves nothing. `NOT` is pushed down as PostgreSQL does (`NOT (id < 1000)`
  is `id >= 1000`, `NOT (a OR b)` is `NOT a AND NOT b`, `NOT (id IS NULL)` is
  `id IS NOT NULL`). The column may be cast to its own type (with its own
  type modifier), or to a domain over it with no constraint or type
  modifier and no collation other than the default or the column's
  (PostgreSQL drops that cast), and qualified with
  its table's name. Arithmetic on integer constants (`+1000`, `1000 + 0`,
  `500 * 4`) counts as the value it computes, under the same type rules as
  a literal; so does `+`, `-` or `*` on `numeric` constants (`+1000.0`,
  `999.5 + 0.5`) compared with a `numeric` column.
- A list of more than 100 values (`IN (…)` or `= ANY (ARRAY[…])`) is proven
  only by a `CHECK` with the identical list: the same values in the same
  order, of the key's type, without duplicates or `NULL` — and never for a
  domain key, a key with a type modifier (`numeric(10,2)`), a `varchar` or
  `char(n)` key or a non-default collation, where PostgreSQL's two arrays
  differ and it scans. The bound's own
  duplicates are dropped and its `NULL` tested apart, as PostgreSQL does, so
  `FOR VALUES IN (1, 1, 2, …, 101, NULL)` is proven by
  `CHECK (id IN (1, 2, …, 101))`.
- Constants of another type are compared between integer types, `date`
  against `timestamp`, and an integer on a `numeric` or `float8` column.
  Not against `timestamptz` (it depends on the time zone), and not a
  constant cast to another type, e.g. `f >= 1::float4` on a `float8`
  column.
- Strings are compared only under `C`, `POSIX`, `ucs_basic`, `pg_c_utf8` or
  `pg_unicode_fast` collations; under the default or a locale collation only
  a `CHECK` with exactly the bound's constants is proven.
- Boolean keys: `CHECK (b)` implies `IN (true)` and `CHECK (NOT b)` implies
  `IN (false)`, but `IN (true, false)` needs `CHECK (b IN (true, false))`.
- A `DEFAULT` bound, when the parent has other partitions, needs the key
  outside every other partition's bound: next to `FROM (0) TO (10)`,
  `CHECK (id < 0 OR id >= 10)` or `CHECK (id >= 100)`; next to
  `IN (1, 2, 3)`, `CHECK (id NOT IN (1, 2, 3))` or `CHECK (id >= 100)`. When
  the other partitions' lists hold more than 100 values together, no
  `CHECK` is proven. A parent that is itself a default partition adds its
  own (the grandparent's other partitions excluded).
- Always reported: a hash bound (no `CHECK` can imply it), an expression
  key, and a key with a non-default operator class or a collation other
  than the column's.

Each case has its own help line; for a hash bound:

```
  help: no CHECK constraint can imply a hash partition's bound: attach public.h1 while it is empty, or create the partition with PARTITION OF and copy the rows into it
```

When the parent has a default partition created by an earlier file,
PostgreSQL also scans it for rows that belong to the new partition, and that
is a second finding — unless the default's validated `CHECK` and `NOT NULL`
constraints exclude the new bound (or, for a partitioned default, each of
its partitions' do): next to `CREATE TABLE e1 PARTITION OF e FOR VALUES FROM
(1000) TO (2000)`, `CHECK (id < 1000)` on the default skips the scan.

```
warning[locking/attach_partition_scan]: ATTACH PARTITION scans every row of the default partition public.e_def under an ACCESS EXCLUSIVE lock, for rows that belong to public.e1
```

Its help suggests that `CHECK` on the default (`NOT VALID`, then
`VALIDATE CONSTRAINT` in an earlier migration).

## Not reported

- A table created earlier in the same file.
- A partitioned table with no partitions, or whose partitions' constraints
  each imply the bound.
- A `DEFAULT` partition attached to a parent with no other partitions, or
  whose `CHECK` excludes every other partition's bound.
- The default partition, when its `CHECK` excludes the new partition's
  bound.

## Configuration

```toml
# Cargo.toml
[package.metadata.typedpg.lint]
attach_partition_scan = "error"   # error | warning | info | off
```
```json
// typedpg.config.json
{ "lint": { "attachPartitionScan": "error" } }
```

Allow one statement with `-- typedpg-lint: allow(attach_partition_scan)`
before it in the migration file.
See [Configuring rules](README.md#configuring-rules).

## Related

- [`detach_partition_blocking`](detach_partition_blocking.md): the other
  direction.
- [`add_constraint_scan`](add_constraint_scan.md): adding the `CHECK`
  without a blocking scan.
- [`validate_constraint_blocking`](validate_constraint_blocking.md): a
  `VALIDATE` in the transaction that added the constraint.
- [`lock_without_timeout`](lock_without_timeout.md): the same statement
  waiting for its lock with no timeout.
