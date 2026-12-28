# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Test Commands

Always use `cargo nextest run --release` instead of `cargo test` — nextest
aggregates results across test binaries into a single summary, and `--release`
runs *much* faster end-to-end on this workspace (the analyzer's DDL/query test
suite is heavy on parsing + interpretation; the optimized binary saves more
than the extra build time costs).

```bash
cargo build                                          # build all crates
cargo build -p typedpg                             # build specific crate
cargo build -p typedpg_wasm --target wasm32-unknown-unknown --profile wasm  # npm runtime's helpers
cargo nextest run --release                          # all tests (no Docker needed)
cargo nextest run --release -p typedpg_core        # core crate only
cargo nextest run --release -p typedpg_macros      # macro crate only
cargo nextest run --release -p typedpg_analyzer    # analyzer crate only
cargo nextest run --release -p typedpg_lint        # lint crate only
cargo nextest run --release -p typedpg             # runtime crate only
cargo nextest run --release --test migrate_integration  # integration tests (requires Docker)
cargo nextest run --release test_name                # run a single test by name
```

All compile-time tests run without Docker. Integration tests for the runtime migration runner use `testcontainers` and require a running Docker daemon.

Note: doctests are not supported by nextest — for those, fall back to `cargo test --doc`.

### Compile-fail snapshots

Every compile-time error the macros report is pinned by
`typedpg_compile_fail`: each binary under `typedpg_compile_fail/fixture/src/bin/`
is one case, and its rendered errors must equal
`fixture/expected/<case>.stderr` (`pass_*` cases must compile). After a
deliberate wording change, re-bless and review the diff:

```bash
cargo nextest run --release -p typedpg_compile_fail           # check
BLESS=1 cargo nextest run --release -p typedpg_compile_fail   # rewrite snapshots
```

### TypeScript

`typedpg_ts` is the TypeScript CLI (`typedpg gen|check|build|serve|migrate`;
it needs a newer Rust than the workspace's MSRV, for oxc), `typedpg_npm` the
npm runtime package (the query runtime, the migration runner and the `.sql`
loaders a production install runs from the cache), `typedpg_npm_cli` the npm
development package (the `typedpg` command and the bundler plugins, with the
platform binaries as optional dependencies), `typedpg_vscode` the editor
extension (SQL highlighting, `.sql` files' errors), `typedpg_ts_example` the
project the end-to-end run uses (`loaders/` in it imports a `.sql` file
itself).

`@cubos/typedpg` carries no binary: its loaders run from the cache `typedpg
build` fills, and the CLI — a devDependency — compiles on demand. The
asynchronous loaders (Bun's `onLoad`, the bundler plugins) compile through a
persistent `typedpg serve` per binary, which keeps the schema in memory and
exits after an idle timeout; the Node hook is synchronous and runs `typedpg
build`. The CLI imports the runtime's cache and binary lookup through
`@cubos/typedpg/internal`, which is not a public API.

The npm runtime and the Rust runner must agree on what a migration is: the
runner's whole logic — the advisory lock and its backoff, the tracking table,
drift checks, the apply/revert/accept flows, every message — is one sans-I/O
state machine in `typedpg_core::migrations::machine`. The Rust runner
(`typedpg/src/migrate/runner.rs`) and the npm one (`typedpg_npm/src/migrate.ts`)
are drivers: they perform each `Step` on their own client and reply. The pure
helpers (statement splitting, drift normalization and hash, ordering,
file-name and tracking-table validation, error and drift messages) live in
the same module. `typedpg_wasm` exports the machine (with handles, so runs
can interleave across awaits) plus those helpers, and the `.sql` loaders'
cache recipe (`typedpg_core::loader_cache`), to the npm runtime. Building
`typedpg_npm` (`npm run build` there) runs `scripts/wasm.mjs` (cargo, wasm32)
and embeds the module in a generated `src/wasm.generated.ts`, so building or
testing the package needs Rust and the wasm target:

```bash
rustup target add wasm32-unknown-unknown
```

The loaders' cache key is one recipe in `typedpg_core::loader_cache`, used by
`typedpg_ts/src/cache.rs` and, through `typedpg_wasm`, by
`typedpg_npm/src/sqlfiles.ts`: change it once, in core, and bump `FORMAT` when
the output must change (the e2e runs the Node hook on a cache `typedpg build`
filled, without the binary). The recipe's actual key material must not change
casually: an existing cache stays valid.

```bash
cargo nextest run --release -p typedpg_ts        # scanner, codegen, incremental project
(cd typedpg_npm && npm ci && npm test)           # runtime unit tests (codecs, wasm bridge)
(cd typedpg_npm_cli && npm ci && npm test)       # command package (after typedpg_npm builds)
(cd typedpg_vscode && npm ci && npm test)        # editor grammars (VS Code's TextMate engine)
scripts/run-ts-e2e.sh                            # everything, on a PostgreSQL container
BLESS=1 scripts/run-ts-e2e.sh                    # rewrite the errors fixtures' expected outputs
```

After changing `typedpg_npm` or `typedpg_npm_cli`, build both (`npm run
build` in each, the runtime first) and `npm install` in `typedpg_ts_example`:
it installs them as copies (`install-links`), as from the registry.

## Regenerating `seed.json`

Never hand-migrate `typedpg_analyzer/src/seed.json` (e.g. with a Python
script) when changing catalog struct shapes. The seed loader tolerates empty
or stale seeds — `typedpg_seed` exports the catalog from a live PG via
testcontainers and overwrites the file. Always regenerate by running:

```bash
cargo run -p typedpg_seed   # requires Docker; takes ~10 seconds
```

Hand-rewriting the seed risks subtle FK drift (e.g. an old aggfinaltype
field repurposed as aggfinalfn would store pg_type oids where pg_proc oids
are expected).

## Architecture

Workspace with crates:

```
typedpg_cli (binary: `cargo typedpg migrate …`, `cargo typedpg lint`)
    ├── typedpg_build (the grammar of the macros' arguments)
    ├── typedpg (runtime: Pool, Executor, migrate)
    │       ├── typedpg_core (shared config and migration helpers — kept small so runtime does not pull pg_query)
    │       └── typedpg_macros (proc macro: sql!)
    │               ├── typedpg_core
    │               └── typedpg_analyzer (compile-time only: lexer, param types, query_info, type_map, static SQL analyzer)
    │                       └── typedpg_pg_query (PostgreSQL parser, built from PostgreSQL's own sources)
    └── typedpg_lint (the `typedpg lint` rules: queries, migrations and the final schema)
            ├── typedpg_analyzer
            ├── typedpg_core
            └── typedpg_pg_query

typedpg_build (build-script support: `record_queries()`, the query record)
    ├── typedpg_analyzer
    └── typedpg_core

typedpg_wasm (the same migration helpers, compiled to WebAssembly for typedpg_npm)
    └── typedpg_core
```

`typedpg_pg_query` compiles PostgreSQL's own sources, imported into
`typedpg_pg_query/postgres/` from the release named by `POSTGRES_VERSION`
(see `typedpg_pg_query/import/README.md`; `cargo run -p typedpg_pg_query_codegen`
regenerates the AST types, walkers and the C-tree converter from the imported
headers). Nothing is compiled from libpg_query any more, and the repository no
longer carries it as a submodule. The imported tree is portable: the
configure-generated `pg_config.h` ends with `import/pg_config_overrides.h`
(per-platform defines, documented there), `import/pg_config_os.h` dispatches to
`port/linux.h`, `port/darwin.h` or `port/win32.h`, and `import/FILES.windows`
names the sources only the Windows/MSVC build compiles. All seven release
targets (glibc and musl Linux on x86_64/aarch64, macOS on x86_64/aarch64,
Windows x64) build the same imported tree.

PL/pgSQL is compiled by PostgreSQL's own compiler (`pl_comp.c`, `pl_gram.c`),
driven by `csrc/plpgsql/` (libpg_query's PL/pgSQL driver, BSD-3-Clause), and
each compiled function is converted straight from its C structs into the
hand-written `typedpg_pg_query::plpgsql` types (`src/plpgsql/convert.rs`, over
the bindgen bindings of `plpgsql.h`). A
`CREATE FUNCTION … LANGUAGE plpgsql` builds a fake `pg_proc` row, registers it
in the syscache and calls `plpgsql_compile` exactly as the validator does; a
`DO` block calls `plpgsql_compile_inline`. Catalog lookups go through the
syscache: `csrc/pg/syscache.c` answers TYPEOID / TYPENAMENSP / NAMESPACEOID /
NAMESPACENAME / RELNAMENSP / RELOID / ATTNAME / ATTNUM / PROCOID from the
caller's `Catalog` while `parse_plpgsql_with_catalog` runs (the search path is
handed to `assign_search_path`, and installing or removing the catalog replays
the syscache invalidation callbacks), and from the release's `postgres.bki`
rows (`postgres/typedpg/builtin_catalog.c`: `pg_type`, `pg_namespace` and the
built-in `pg_collation`s) otherwise. Parameter `DEFAULT` expressions are not
transformed (the expression parser is not carried; the analyzer validates them
itself), and nothing is executed.

### The evaluator (`typedpg_analyzer/src/eval`)

What a constant expression evaluates to has one answer in the analyzer:
`eval`. It folds the transformed tree (`ddl/cooked.rs`) the way
`eval_const_expressions` does and runs PostgreSQL's own C functions over the
constants (`typedpg_pg_query::eval`, `csrc/pg/eval.c`), with values as text.
Never compute one in Rust (an integer sum, a comparison of literals, a
literal's value): ask it. What must hold:

- **Not certain is `Unknown`**, which no caller turns into an error: a
  function that isn't listed, a setting-dependent text, a collation other
  than C, a clock, a function a migration changed, a budget exceeded. An
  `Error` is one every execution raises, with PostgreSQL's SQLSTATE and
  message; one a condition may skip isn't certain.
- **A literal is read by its type's input function.** `eval::input` reads those
  of the built-in types, the containers of them included; `literal_input.rs`
  only what the catalog has a say in: enums, domains, composites and the
  containers of user types, which PostgreSQL's code splits into parts
  (`typedpg_pg_query::eval::Parts`). `xml` and the reg* types have their own
  modules; `money` depends on the server's locale, and only its errors are
  known.
- **What depends on the session names it.** `eval::Session` holds DateStyle,
  IntervalStyle, TimeZone, `extra_float_digits` and `bytea_output` as the
  migrations declare them (`SET`, `ALTER DATABASE | ROLE … SET`). Undeclared,
  they are unknown in an application's session (`initdb` sets DateStyle and
  TimeZone after the machine's locale and zone, a client sets any of them), and
  PostgreSQL's defaults in the migrations' own, where literals are read.
  What a migration runs, or plans as it stores it (an index's expression), is
  planned under them too (`Session::planning`); what another session plans
  knows none: a view's columns are proven as it is created, but
  its reader runs it. A routine's body knows none of
  them (its `SET` clause, its caller's). A zone whose offset changed over time,
  or a role's own different setting, is unknown. A stable function runs only
  where the expression executes, never at plan time.
- **A condition goes through `eval::truth`** (what an execution finds: a
  CHECK, a trigger's WHEN, a PL/pgSQL IF) or `eval::folded_truth` (what the
  planner folds: a WHERE), with the constants its caller knows of what it
  reads; `eval::over_scope` / `over_row` ask one expression several questions
  (a column being NULL, each value it may hold). `tests/query/conditions.rs`
  holds the same conditions evaluated in each place.
- **A PL/pgSQL expression goes through `eval::plpgsql`**, each variable a
  parameter with the values it may hold. PostgreSQL plans a simple one once
  for any values: a constant part that fails raises whatever they are (`v > 0
  AND 1/0 = 1`). With a sub-select, an aggregate or a window function that
  isn't certain.
- **A value travels as text every setting reads the same** (an ISO date, an
  instant in UTC, an ISO 8601 interval, a float's shortest digits). Only a
  literal being read and a text being written go through the session's
  settings.
- **Only listed functions run, over listed types.** `src/eval/allowed.txt` is
  generated from the seed and the imported sources: `cargo run -p typedpg_seed
  -- allowed` (no Docker). The types are `TYPES`; to leave a function out, add
  it to `EXCLUDED` in `typedpg_seed/src/lib.rs` with the reason.
- **A listed function is proven**: `tests/eval_oracle.rs` compares each with a
  real PostgreSQL over edge and random values, and fails for one no case gets
  a value from (`scripts/run-pg-sanity.sh eval_oracle`). Arrays are taken
  apart and joined in Rust (`eval/array.rs`), since PostgreSQL's functions over
  them look the element's type up in a catalog; `eval/tests.rs` compares random
  expressions of them with the server.

### Compile-time pipeline (`sql!` macro)

1. Parse macro input: `sql!(executor, "SQL with $params", name = value)`
2. Lex SQL via `typedpg_analyzer::lexer::lex()` — rewrites `$name` → `$1`, extracts `$..spread`
3. Load config from `[package.metadata.typedpg]` in consumer's `Cargo.toml`
4. Build schema snapshot from seed + migrations via DDL interpreter (in-memory, no Docker)
5. Static analysis: parse SQL with `typedpg_pg_query` (PostgreSQL's parser), resolve types and nullability against snapshot
6. `codegen::generate()` — emit anonymous output struct, typed query builder, `.fetch_all()/.fetch_one()/.fetch_optional()/.execute()` methods

### The query record (`typedpg_build`)

`typedpg_build::record_queries()`, called from a user crate's `build.rs`,
reads the crate's `sql!` / `copy_in!` calls (`typedpg_build/src/source.rs`),
analyzes them and writes `OUT_DIR/typedpg_query_record.json`, whose hash goes
to the crate as `TYPEDPG_QUERY_RECORD`. The macros
(`typedpg_macros/src/recorded.rs`) generate from the record when it has the
statement and matches the hash, and then depend on that hash alone; otherwise
they run steps 4 and 5 and depend on the migrations. A compiler cache thus
reuses a crate no migration affected. What must hold:

- **Everything codegen reads is in the record** (`typedpg_analyzer::record`),
  in the crate's sources, or in `RecordedConfig`. Codegen never sees a
  `PgCatalog`: what is not recorded would change without the cache noticing.
- **Nothing in the record moves with an unrelated migration**: no OID the
  database assigns, no path, a fixed order.
- **Both sides analyze through `typedpg_analyzer::schema`**, so a recorded
  analysis is the one the macro would have made. A statement that fails is not
  recorded: the macro reports it.

- **What the analysis reads is in `inputs_hash`** (`typedpg_build/src/lib.rs`):
  the build script, which runs at every source change, reuses its previous
  record while that hash is the same.

- **What reads the migrations while a crate compiles reads the inventory too**
  (`recorded::inventory`): under Forge no directory is watched, and Forge
  finds a crate by the files its last compilation read, without expanding the
  macros, so an *added* migration is seen only through that file.

`typedpg_build/tests/cache.rs` proves it with a real sccache and
`tests/forge.rs` with a real [Forge](https://github.com/0xtlt/forge) (each
skipped when the tool is not in the `PATH`, required with
`TYPEDPG_REQUIRE_SCCACHE=1` / `TYPEDPG_REQUIRE_FORGE=1`).

### Runtime

- `Pool` wraps `deadpool-postgres`, constructed from a connection URL
- `Executor` trait implemented for `Pool`, `&Pool`, `Client`, `Transaction<'_>`
- Migration runner uses advisory locks (`pg_advisory_lock`) and per-migration transactions (opt-out via `-- no-transaction` first line)

## Configuration

Users configure via `[package.metadata.typedpg]` in their `Cargo.toml`:

```toml
[package.metadata.typedpg.database]
migrations = "./migrations"

[package.metadata.typedpg.migrations]
table = "public._migrations"
lock_id = 713705
use_transaction = true

# Single unified type map. The `sql!` macro infers the (de)serialization
# strategy from each PG type's kind: JSONB domain, enum, composite, or scalar.
[package.metadata.typedpg.types]
user_preferences = "crate::domains::UserPreferences"  # JSONB domain
post_status = "crate::PostStatus"                     # enum
"public.address" = "crate::Address"                   # composite type
```

**Only a fresh PostgreSQL and the migrations exist.** The catalog starts
from the seed — what initdb creates: `pg_default` / `pg_global`, the
bootstrap superuser and the predefined `pg_*` roles, the seed's schemas,
collations and text-search objects — and adds what the migrations and a
database's `extra_migrations` create. Naming anything else (a role the
infrastructure creates, a DBA's tablespace, a schema from outside) is the
error PostgreSQL raises — `role "x" does not exist` (42704),
`schema "x" does not exist` (3F000), `tablespace "x" does not exist`
(42704), `collation "x" for encoding "UTF8" does not exist` (42704) —
followed by a hint to declare the object in the database's
`extra_migrations`. Forms PostgreSQL accepts for a missing object
(`DROP ROLE IF EXISTS`, `CREATE SCHEMA IF NOT EXISTS`, …) still behave as
PostgreSQL's, and a `search_path` entry naming a missing schema is
skipped, never an error. The migrations' connecting user remains the
bootstrap superuser (`PgCatalog::MIGRATIONS_USER`).

## Implementation Status

The `sql!` macro is wired end-to-end with static analysis (no Docker needed at compile time). For high-level context see `PROJECT_GOAL.md` and `README.md`.

## Differential testing (`pg_sanity`) & the error-message contract

The `pg_sanity` feature mirrors every `apply_sql` / `analyze` onto a real
PostgreSQL and asserts they agree (see `typedpg_analyzer/src/pg_sanity.rs`,
run via `scripts/run-pg-sanity.sh`; `PG_IMAGE=typedpg-extensions:pg19`, built by
`scripts/build-extensions-image.sh`, adds the bundled third-party extensions —
PostGIS, pgvector, pg_cron, pgmq, pg_jsonschema). A differential fuzzer
(`typedpg_analyzer/tests/fuzz/main.rs`, `#[ignore]`d) generates queries to surface
new disagreements automatically.

**Catalog state.** After every migration both sides accept, the mirror also
compares the system catalogs (`pg_sanity/catalog_state.rs`, on by default in
`scripts/run-pg-sanity.sh`; `PG_SANITY_CATALOG_LOG=<file>` logs instead of
panicking): the server's user rows, exported like `seed.json`
(`typedpg_analyzer::catalog_export`), must equal the analyzer's, OIDs
mapped to names; what is compared and what is deliberately normalized is
listed there. `tests/catalog_oracle` feeds it migration corpora
(`CATALOG_CORPUS`) and random DDL, and minimizes a divergence.

**Uncertain state.** A `DO` block, procedure or PL/pgSQL function a
migration's statement runs, whose effect depends on what the analyzer
can't know (a loop over a table's rows, an `EXECUTE` of a computed
string, a condition it can't decide), is not run: what it may do is
classified statement by statement (`typedpg_analyzer/src/ddl/uncertain.rs`,
`ddl/symbolic.rs`, `ddl/calls.rs`). Anything that changes what later
analysis reads fails the migration statement that runs it
(`Uncertain::unfollowable`, `ddl::structural_error`): the schema's
*structure* (relations, columns, types, indexes, partitions, routines,
triggers, event triggers, rules, policies, extensions or schemas created,
altered, renamed or dropped, a temporary table that outlives its
transaction), routines redefined, privileges and memberships granted or
revoked (including to PUBLIC), roles created, altered, dropped or renamed
or their attributes or settings, owners, default privileges, custom
settings (`prefix.name` — `current_setting` of one in a body the analyzer
follows is read from the catalog, so changing it out of sight would
change those decisions), row-level security turned on or off, trigger
states (`ENABLE`/`DISABLE TRIGGER`), a computed `role`,
`session_authorization` or `search_path`, a statement of unknown kind,
and a call to a C function that runs SQL given as text on another
connection: the `dblink` family that takes a query (`dblink`,
`dblink_exec`, `dblink_open`, `dblink_send_query` — the other `dblink*`
functions take no query text, and read-only SPI built-ins like
`query_to_xml` stay accepted). The error names the code and what it may
do, with the advice to rewrite it as plain statements and, for a
migration that already ran, to record the rewrite with `migrate accept`.
There are no bounds to guess between: checks read the catalog as it
certainly is, and within a statement that recorded such a change a
failing nested statement's error becomes uncertain (the statement fails
at its end either way). Extension scripts the analyzer models are
exempt. One idiom is modeled exactly: `BEGIN CREATE ROLE x; EXCEPTION
WHEN duplicate_object THEN …; END`, and `IF NOT EXISTS (SELECT FROM
pg_roles WHERE rolname = 'x') THEN CREATE ROLE x …` — the catalog is
authoritative for a literal role name (absent creates it, present runs
the handler or skips the branch, certainly; a duplicate with no matching
handler propagates). What changes nothing the analyzer reads stays
accepted: rows written or truncated, a materialized view refreshed
(recorded only so an unpopulated view stops being certainly empty), a
temporary table created `ON COMMIT DROP` (with its same-transaction
rule below), settings no analysis reads (`set_config` of a known
non-custom one per row), and the narrow statements: `SET CONSTRAINTS`,
`ALTER TABLE … SET (…)` / `RESET (…)`, `ALTER SEQUENCE … RESTART`,
`REPACK` without an index, `REINDEX`, `DROP TABLE IF EXISTS pg_temp.…`
of a table the catalog lacks. A temporary table created `ON COMMIT DROP`
out of sight matters until its transaction ends: a later statement of
the transaction naming a relation (by a name it may have) without a schema
fails too. What users hit: PostGIS `AddGeometryColumn(…)` or
`postgis_extensions_upgrade()` called from a migration, `pgmq.create`
called per row, a `GRANT` loop over `pg_roles`, a temporary table that
outlives its transaction, an event trigger that creates objects on every
new table (from it on, every DDL statement fails). User code a statement
runs without the analyzer running it — a routine called per row, in a
PL/pgSQL expression or `PERFORM` it can't follow, a `SECURITY DEFINER`
or `SET` routine, a trigger a write fires (for its events; a view's base
table's, the foreign keys' cascades, rules), an event trigger a DDL
statement fires, and what a query's analysis finds it runs (defaults,
constraints, operators, casts, views, policies, aggregates' support
functions) — is classified the same way (`ddl/calls.rs`): every statement
of it may run, and the statement fails if any of them may change what
the analyzer reads.

**Nullability soundness.** Describe says nothing about nullability, so the
mirror also *executes* every accepted query, in a rolled-back transaction,
over adversarial rows it seeds into every table (NULL in each nullable
column, a second fully-filled row, foreign keys leaving parents unmatched,
then rows mixing NULL and filled columns so each side of a CHECK tying
columns together has one), plus, when the schema has them, rows breaking
a `NOT VALID` constraint (dropped inside the rolled-back transaction,
parents of `NOT VALID` foreign keys deleted under
`session_replication_role = replica`) and rows a deferrable constraint
lets stand until COMMIT (`SET CONSTRAINTS ALL DEFERRED`, its parents
deleted, its unique rows duplicated)
and fails if a value inferred NOT NULL — a column, a `Some(false)` array
element, a non-nullable record field — comes back NULL
(`typedpg_analyzer/src/pg_sanity/soundness.rs`). A divergence there is a
soundness bug in the analyzer: fix the inference, never the expectation.

**Lint soundness.** `scripts/run-lint-oracle.sh` runs every lint finding over the
same scenarios (`typedpg_lint/src/rules/oracle.rs`): a `--fix` must keep rows, row
count, table contents and SQLSTATE, and a claim (never NULL, always true, at most one
row, …) runs as an assertion or equivalent query. A broken claim is a rule bug.
It also runs `deployed_query_breakage` against PG (`typedpg_lint/src/deployed_oracle.rs`,
its own tests and the `deployed_oracle_corpus` test): deployed queries are called with
sampled values before and after the new migrations, over seeded rows; a call that breaks
with no finding, or that runs where a finding says it can't, is a rule bug.

**Migration rules.** Under `pg_sanity`, every `lint_migrations` call is replayed
statement by statement on PG (`typedpg_lint/src/migration_oracle.rs`), recording the
locks gained (`pg_locks`), rewrites and index builds (`relfilenode`) and scans
(`pg_stat_xact_*`, `DEBUG1` "verifying table"). A message must match what PG did, and a
write-blocking lock without `lock_timeout`, a rewrite, an index build or a scan under a
write-blocking lock on an existing table must be reported. `scripts/run-migration-oracle.sh`
runs its corpus (docs, the analyzer suite's migrations, generated `ALTER TABLE` & co.).

**Declared constraints are trusted — once validated.** Nullability
inference may rely on what the schema states — a foreign key's referenced
row exists, a CHECK holds for every row — but only from constraints PG
has checked against every row: a `NOT VALID` one counts only after a
`VALIDATE CONSTRAINT`, and a deferrable one (either `INITIALLY` mode;
`SET CONSTRAINTS … DEFERRED` can defer an `INITIALLY IMMEDIATE` one too)
never, for foreign keys, uniqueness or functional-dependency proofs
alike. `NOT ENFORCED` ones are ignored as before. The lint rule
`unvalidated_constraint` reports a constraint left `NOT VALID` at the end
of the migrations. The exceptions are what PG itself doesn't enforce or
what can hide rows: row security on a referenced table,
`DISABLE TRIGGER ALL` (which turns foreign-key checks off), foreign keys
under row locking (EvalPlanQual re-joins a re-fetched row), constraints an
inheritance child doesn't carry (foreign keys, `NO INHERIT`), and a NOT
NULL domain on a column without its own NOT NULL (PG stores a NULL already
of the domain type unchecked). Constraints still bind the rows a
statement writes — `NOT VALID` included, deferrable ones at COMMIT — so
errors about written rows (a literal a CHECK rejects, `ON CONFLICT`
arbiters) are PG's own and unchanged.

**Error-message contract — single-error fidelity only.** When the analyzer
rejects a query, its message must *start with* PG's server-side message
verbatim (extra trailing detail / hints are fine). This contract applies to
queries with a **single** error: there, the analyzer must report the *same*
error PG would.

**SQLSTATE contract.** `AnalyzeError` variants map 1:1 to PG error codes via
`AnalyzeError::sqlstate()` (a pure variant → code mapping — never derive a
code from message text). When it returns `Some`, the oracle also asserts the
code matches the live server's `DbError::code()`. New PG-verbatim wordings
go through a `pgmsg` constructor that picks the variant carrying the right
code; multi-code buckets (`Invalid`, `InvalidLiteral`, `TypeMismatch`)
return `None` and are compared on wording only.

**Errors that every execution raises.** A query PG prepares but can never
execute successfully (e.g. `INSERT INTO` a materialized view: PREPARE
succeeds, `CheckValidResultRel` fails every execution, whatever the rows)
is rejected at compile time with the error the execution raises. That is
stricter than PREPARE, and correct: the oracle's execute fallback runs such
a query and compares against the runtime error.

One deliberate exception goes further: writing a literal `NULL` (or
`DEFAULT` where the column has no default) into a NOT NULL column (or NOT
NULL domain) is rejected at compile time in UPDATE and
MERGE too, although PG fails only the executions that touch a row (an UPDATE
or MERGE matching nothing succeeds). Such a statement is a bug whenever it
does anything, so typedpg reports it; those tests call `skip_pg_sanity`,
since the oracle's execute fallback runs against empty tables. A column's
own NOT NULL is checked only after the BEFORE ROW triggers
(`ExecConstraints`), so the NULL is accepted when a BEFORE ROW trigger for
the event — on the table, on the partition the row is routed to (any, when
the route is unknown), or (UPDATE) a BEFORE ROW INSERT one on a partition a
row may move to, when the SET list assigns a partition key column — can
replace it. Only a trigger that fires counts: enabled in an ordinary session
(`O` or `A`, not disabled nor `REPLICA` — for every check that counts on a
trigger rewriting the row), in a plain UPDATE one whose `UPDATE OF` columns
include an assigned one, and whose `WHEN`, read with the values written, is
not surely FALSE or NULL (MERGE and ON CONFLICT DO UPDATE don't check
`UPDATE OF` nor `WHEN`). What can't be decided keeps the NULL accepted.
A NOT NULL domain fails as the row is built, before any trigger, and stays
rejected. A NULL given for an identity column under `OVERRIDING USER VALUE`
is never stored (the sequence's value is) and is accepted too. Likewise, an
expression that fails every time it is evaluated — a multidimensional
`ARRAY[ARRAY[a], NULL]` whose sub-arrays can never agree in dimensions — is
rejected even where no row reaches it.

Another deliberate exception: a migration statement running code whose
effect on what typedpg reads can't be followed fails (see "Uncertain
state" above), although PG runs it. The mirror takes that error as
expected: it stops comparing for that catalog (`pg_sanity_tainted`),
the two catalogs parting there.

When a query has **multiple simultaneous errors**, we deliberately do **not**
require the analyzer to pick the *same* error PG reports first. PG's
error-reporting order follows its own parse/transform sequence (it resolves an
expression's functions/operators/types before applying clause-placement rules
like "aggregate not allowed in WHERE", and processes clauses in its own order),
and matching that ordering everywhere is neither tractable nor valuable. So:

- A divergence where both sides reject but pick a *different* error on a
  multi-error query is **not a bug** — don't chase it.
- The fuzzer encodes this: its **single-fault** mode (one mutation over a
  known-valid query) produces single-error cases whose reports *must* match —
  those findings are high-signal. Multi-fault findings are tagged separately
  and treated as likely error-ordering noise.

## Coding conventions

### Rendering qualified PostgreSQL names

Never format a qualified PG identifier with `format!("{schema}.{name}")` or
`format!("\"{schema}\".\"{name}\"")`. PG's quoting rules are non-trivial
(quoting only when necessary, escaping `"` as `""`), and bare concatenation
loses the round-trip guarantee — `"foo.bar".baz` and `foo."bar.baz"` would
collide on a plain `format!`.

Always use `typedpg_core::QualifiedName::new(schema, name).to_string()`
(or pass the `QualifiedName` directly to `format!("{}", qn)`). The
`Display` impl handles the quoting and is the canonical way to render
these names — including in error messages, whenever PG quotes them.

The exception is an error message PG itself builds from the raw names: the
verbatim contract wins, so render exactly what PG's `errmsg` does. E.g.
`RangeVarGetRelidExtended` reports `relation "%s.%s" does not exist` with
neither quoting nor escaping (`"My Schema"."a""b"` → `relation "My
Schema.a"b" does not exist`). Cite the PG `errmsg` in a comment where you
do this.
