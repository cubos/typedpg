//! Nullability soundness oracle.
//!
//! PG's Describe says nothing about nullability, so the type comparison in
//! [`super::PgSanityServer::compare_analyze_matches`] can't check typedpg's
//! core promise: a column the analyzer infers NOT NULL (which `sql!` maps
//! to a non-`Option` Rust type) never comes back NULL. This module checks
//! it by running every accepted query over adversarial data and looking at
//! what comes back.
//!
//! Each check runs in one transaction on the query session, rolled back at
//! the end, over four cumulative scenarios:
//!
//! 1. `as-is` — the tables as the migrations left them (usually empty):
//!    aggregates over empty sets, scalar subqueries returning no row, outer
//!    joins against an empty side.
//! 2. `nulls` — plus one row per table with every nullable column NULL
//!    (NOT NULL composite columns get a value whose fields are all NULL,
//!    NOT NULL arrays one holding a NULL element, NOT NULL dates,
//!    timestamps and intervals infinity).
//! 3. `full` — plus one row per table with every column filled. Foreign
//!    keys of both rows point at the referenced table's first row, so the
//!    second parent row has no children: outer joins see matched and
//!    unmatched rows at once.
//! 4. `mixed` — plus, in tables with CHECK constraints, up to 8 rows
//!    mixing NULL and filled nullable columns (one NULL, or one filled,
//!    under either variant), so rows on each side of a constraint tying
//!    columns together (`kind <> 'a' OR a_id IS NOT NULL`) exist.
//! 5. `bounds` — plus rows holding, one column at a time (the others
//!    filled), the values a refinement may hinge on: each literal of the
//!    column's CHECK constraints and domains with its neighbours (b - 1,
//!    b, b + 1 of an integer; b ± 0.001 of a numeric; b ± a day and a
//!    microsecond of a date or timestamp), every label of an enum, and
//!    the query's own literals with their neighbours.
//! 6. `extremes` — plus rows holding each type's special values the same
//!    way: integer extremes, numeric and float NaN and infinities, date
//!    and timestamp infinities, the empty string.
//! 7. `not-valid` — only when a table has a `NOT VALID` constraint: in a
//!    savepoint, those CHECK and NOT NULL constraints are dropped (the
//!    savepoint's rollback restores them), the validated copies their
//!    partitions and inheritance children held, which the drop takes with
//!    it, are added back to each (PostgreSQL rejects rows breaking those
//!    in the real schema), fresh null/full rows are
//!    seeded with `session_replication_role = replica`, and one row of
//!    each `NOT VALID` foreign key's child is pointed at a parent key
//!    that does not exist, so rows breaking the constraints are there to
//!    be read. Inference must not have trusted a `NOT VALID` constraint
//!    over them. (Deleting the parents instead would also orphan
//!    children of *validated* keys referencing the same table — a state
//!    PostgreSQL never allows, which would blame sound inference.)
//! 8. `deferred` — only when a deferrable constraint exists: the same,
//!    inside `SET CONSTRAINTS ALL DEFERRED` (either `INITIALLY` mode),
//!    orphaning one row of each deferrable foreign key and duplicating
//!    a row of each deferrable unique table, so the violations a
//!    transaction may hold until COMMIT are there to be read.
//!
//! Scenarios 5 and 6 come last because their values make more queries
//! fail at runtime (an overflow, an infinity a function rejects), which
//! skips only that scenario.
//!
//! The rows come from `seed.sql`'s `typedpg_seed`, which introspects the
//! scratch database and builds INSERTs that respect NOT NULL, defaults,
//! identity / generated columns, CHECKs (by retrying with filled values)
//! and foreign keys (by retrying in passes); a table it can't seed is
//! skipped and reported. A RANGE or LIST partitioned table is seeded
//! through its partitions, each with key values its bound takes (a
//! DEFAULT partition also with the NULL key and one outside the others);
//! a foreign table is reported as not seedable. Seeding plans are cached
//! per schema generation (every DDL batch bumps it) and replayed.
//!
//! A query that read a relation the seeder left empty (in a scenario that
//! seeds, the relations from PG's generic plan, views and partitions
//! expanded) only ran over part of the adversarial data, and one that
//! failed in every scenario over none of it: both are counted
//! (`read_unseeded`, `never_executed`), and `PG_SANITY_STRICT_SEED=1`
//! makes either a divergence naming the query and the relations.
//!
//! Parameters bind NULL when the analyzer lets them be NULL, and a sample
//! value of their type (in text format) otherwise; a query with a NOT NULL
//! parameter of a type with no sample isn't executed (NULL there would
//! break the analyzer's premise, not its inference). A column whose
//! PG-side name carries the `!` annotation is the user's own NOT NULL
//! claim, not an inference, and isn't checked.
//!
//! A column's [`crate::Refinement`] is a promise too: one refined finite
//! never comes back an infinite date, timestamp or interval, one refined
//! to a set of values never comes back another, and an integer never
//! comes back out of its range, nor a `numeric`, date or timestamp out of
//! its bounds.
//!
//! Only SELECT / INSERT / UPDATE / DELETE / MERGE statements run; queries
//! calling server-administration functions with effects that outlive a
//! rollback (`pg_terminate_backend`, advisory locks, …) don't. Runtime
//! errors (a CHECK the seeded data violates, a cast the sample value
//! fails) only skip that scenario: the oracle reports what it saw, not
//! what it couldn't run. `PG_SANITY_NULLABILITY=0` turns the check off;
//! `TYPEDPG_SOUNDNESS_STATS=<file>` appends per-catalog counters to a file
//! (`scripts/run-pg-sanity.sh` prints their totals).

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;

use bytes::BytesMut;
use postgres::types::{Format, FromSql, IsNull, ToSql, Type as PgType};
use postgres::{Client, Statement, Transaction};

use super::{Divergence, DivergenceKind, NullParam};

pub mod lint;
use crate::resolve::AnalyzedQuery;
use crate::types::Type;

/// The PL/pgSQL helpers, created in the query session's `pg_temp`.
pub(crate) const SEED_SQL: &str = include_str!("seed.sql");

/// Rows read per scenario: enough to see every seeded combination, bounded
/// so a `generate_series` over millions stays cheap.
const MAX_ROWS: i32 = 1000;

/// Substrings of calls whose effects outlive the rolled-back transaction or
/// reach other sessions; a query mentioning one isn't executed.
const UNSAFE_CALLS: &[&str] = &[
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_switch_wal",
    "pg_promote",
    "pg_sleep",
    "advisory",
    "replication_slot",
    "replication_origin",
    "pg_log_backend",
    "pg_log_standby",
    "pg_stat_reset",
    "pg_stat_clear",
    "lo_import",
    "lo_export",
    "pg_file_",
    "pg_read_",
    "pg_ls_",
    "pg_backup_",
    "pg_wal_replay",
    "pg_import_system_collations",
    "pg_create_restore_point",
    // Contrib extensions' (PG 18.6's volatile members, from pg_proc):
    // dblink and postgres_fdw open, close and use connections to servers;
    // the rest write shared state no rollback undoes, or reach files.
    "dblink",
    "postgres_fdw_",
    "pg_stat_statements_reset",
    "pg_buffercache_evict",
    "heap_force_",
    "pg_truncate_visibility_map",
    "pg_prewarm",
    "autoprewarm_",
    "xslt_process",
];

/// The cumulative scenarios, in order: name and seeding mode (0 = none).
const SCENARIOS: [(&str, i32); 6] = [
    ("as-is", 0),
    ("nulls", 1),
    ("full", 2),
    ("mixed", 3),
    ("bounds", 4),
    ("extremes", 5),
];

/// The seeding mode that also takes the query's literals.
const BOUNDS_MODE: i32 = 4;

/// The query's literals `bounds` tries at most.
const MAX_LITERALS: usize = 12;

/// What `typedpg_seed(mode)` did: the INSERTs that succeeded, in order,
/// the tables it skipped (`table: reason`), and the relations those
/// left empty (the skipped one and its partitions), each with its skip.
#[derive(Debug, Clone, Default)]
struct SeedPlan {
    inserts: Vec<String>,
    skips: Vec<String>,
    unseeded: Vec<(u32, String)>,
}

impl SeedPlan {
    /// The plan `typedpg_seed`'s `(kind, detail)` rows describe.
    fn from_rows(rows: &[postgres::Row]) -> Self {
        let mut plan = SeedPlan::default();
        for row in rows {
            let kind: String = row.get(0);
            let detail: String = row.get(1);
            match kind.as_str() {
                "insert" => plan.inserts.push(detail),
                // The relations of the skip right before.
                "unseeded" => {
                    if let (Ok(oid), Some(skip)) = (detail.parse(), plan.skips.last()) {
                        plan.unseeded.push((oid, skip.clone()));
                    }
                }
                _ => plan.skips.push(detail),
            }
        }
        plan
    }
}

/// The oracle's counters (see the module docs), as
/// `$TYPEDPG_SOUNDNESS_STATS` gets them, for tests to read in process.
#[derive(Debug, Clone, Default)]
pub struct SoundnessStats {
    /// Queries with a NOT NULL promise that were executed.
    pub checked: u64,
    /// Scenario executions that returned rows (or ran to completion).
    pub executions: u64,
    /// Checked queries that read a relation the seeder left empty.
    pub read_unseeded: u64,
    /// Checked queries that failed in every scenario.
    pub never_executed: u64,
    /// Every distinct `table: reason` the seeder skipped.
    pub seed_skips: Vec<String>,
    /// Every distinct INSERT the seeder ran.
    pub seeded: Vec<String>,
}

#[derive(Debug, Default)]
struct Stats {
    /// Queries with a NOT NULL promise that were executed.
    checked: u64,
    /// Scenario executions that returned rows (or ran to completion).
    executions: u64,
    /// Scenario executions that failed at runtime (skipped).
    exec_errors: u64,
    /// Accepted queries with nothing to check (every column nullable).
    no_promise: u64,
    /// Accepted queries of a kind that isn't executed (utility, CALL, …).
    not_executable: u64,
    /// Queries skipped for calling an unsafe function.
    unsafe_calls: u64,
    /// Queries skipped for a NOT NULL parameter of a type with no sample.
    no_param_sample: u64,
    /// Every distinct `table: reason` the seeder skipped.
    seed_skips: BTreeMap<String, u64>,
    /// Every distinct INSERT the seeder ran.
    seeded: std::collections::BTreeSet<String>,
    /// Checked queries that read a relation the seeder left empty.
    read_unseeded: u64,
    /// Checked queries that failed in every scenario.
    never_executed: u64,
    /// The runtime errors of `exec_errors`, by SQLSTATE.
    exec_error_codes: BTreeMap<String, u64>,
    /// Simplified queries executed next to the one written.
    equivalence_checked: u64,
    /// Scenarios in which both ran and their results were compared.
    equivalence_compared: u64,
    /// Simplified queries whose rows were compared by count only: a
    /// `LIMIT`, `OFFSET` or `DISTINCT ON` picks some arbitrarily.
    equivalence_counts_only: u64,
    /// Scenarios whose results differed under a volatile call, which makes
    /// two runs differ: not compared.
    equivalence_volatile: u64,
    /// Simplifications not executed: a NOT NULL parameter has no sample.
    equivalence_no_param_sample: u64,
    /// Rows each seeding scenario inserted, summed over the checks.
    seeded_rows: BTreeMap<String, u64>,
    /// Successful executions per scenario.
    scenario_executions: BTreeMap<String, u64>,
}

/// Per-server oracle state.
pub(super) struct Soundness {
    enabled: bool,
    installed: bool,
    /// Whether the lint oracle's assertion functions exist (see [`lint`]).
    lint_installed: bool,
    /// Bumped on every DDL batch: seeding plans and parameter samples are
    /// valid for one schema generation only.
    schema_gen: u64,
    /// Per (generation, mode, literals): only the `bounds` mode's plan
    /// depends on the query's literals; the other modes' key has none.
    plans: HashMap<(u64, i32, Vec<String>), SeedPlan>,
    param_texts: HashMap<(u64, u32, i32), Option<String>>,
    /// This generation's `NOT VALID` / deferrable constraint statements
    /// for the extra scenarios, built once from the mirror's catalog.
    unvalidated: Option<UnvalidatedParts>,
    stats: Stats,
    /// `PG_SANITY_STRICT_SEED=1`: a query that read a relation the seeder
    /// left empty, or never ran, is a divergence.
    strict_seed: bool,
    /// The check under way's relations left empty (with their skip), and
    /// its scenarios' runtime errors.
    current_unseeded: BTreeMap<u32, String>,
    current_errors: Vec<String>,
}

/// The statements the `not-valid` and `deferred` scenarios run in their
/// savepoints, built from the mirror's `pg_constraint` / `pg_index`.
#[derive(Debug, Clone, Default)]
struct UnvalidatedParts {
    /// `ALTER TABLE … DROP CONSTRAINT …` for each `NOT VALID` CHECK and
    /// NOT NULL constraint (in the savepoint; rolled back with it).
    drops: Vec<String>,
    /// `ALTER TABLE … ADD CONSTRAINT …` giving back to each partition or
    /// inheritance child the validated copy of a dropped constraint it
    /// held (not local: the drop removes it), outermost first.
    restores: Vec<String>,
    /// One child row of each `NOT VALID` foreign key pointed at a parent
    /// key that does not exist.
    fk_orphans_not_valid: Vec<String>,
    /// The same for each deferrable foreign key.
    fk_orphans_deferred: Vec<String>,
    /// `INSERT INTO t SELECT * FROM t LIMIT 1` for each table with a
    /// deferrable unique index (a duplicate under `SET CONSTRAINTS …
    /// DEFERRED`).
    duplicates: Vec<String>,
}

impl Soundness {
    pub(super) fn new() -> Self {
        Self {
            enabled: std::env::var("PG_SANITY_NULLABILITY").map_or(true, |v| v != "0"),
            installed: false,
            lint_installed: false,
            schema_gen: 0,
            plans: HashMap::new(),
            param_texts: HashMap::new(),
            unvalidated: None,
            stats: Stats::default(),
            strict_seed: std::env::var("PG_SANITY_STRICT_SEED").is_ok_and(|v| v == "1"),
            current_unseeded: BTreeMap::new(),
            current_errors: Vec::new(),
        }
    }

    /// The counters so far.
    pub(super) fn stats(&self) -> SoundnessStats {
        let s = &self.stats;
        SoundnessStats {
            checked: s.checked,
            executions: s.executions,
            read_unseeded: s.read_unseeded,
            never_executed: s.never_executed,
            seed_skips: s.seed_skips.keys().cloned().collect(),
            seeded: s.seeded.iter().cloned().collect(),
        }
    }

    /// The schema (or the migrations' data) may have changed.
    pub(super) fn schema_changed(&mut self) {
        self.schema_gen += 1;
        self.plans.clear();
        self.param_texts.clear();
        self.unvalidated = None;
    }

    /// Execute `stmt` (prepared from `sql`, which the analyzer accepted as
    /// `ours`) over the adversarial scenarios and return a divergence if a
    /// value the analyzer promised NOT NULL comes back NULL.
    pub(super) fn check(
        &mut self,
        client: &mut Client,
        sql: &str,
        ours: &AnalyzedQuery,
        stmt: &Statement,
        finite_params: &std::collections::HashSet<u32>,
    ) -> Option<Divergence> {
        if !self.enabled {
            return None;
        }
        // Columns whose PG name ends in `!` carry the user's annotation.
        let checked: Vec<bool> = stmt
            .columns()
            .iter()
            .map(|c| !c.name().ends_with('!'))
            .collect();
        let has_promise = ours.columns.iter().zip(&checked).any(|(c, &on)| {
            on && (!c.nullable
                || has_inner_promise(&c.pg_type)
                || c.refinement != crate::refine::Refinement::NONE
                || c.elem_refinement != crate::refine::Refinement::NONE)
        });
        if !has_promise {
            self.stats.no_promise += 1;
            return None;
        }
        if !is_executable(sql) {
            self.stats.not_executable += 1;
            return None;
        }
        let lower = sql.to_ascii_lowercase();
        if UNSAFE_CALLS.iter().any(|f| lower.contains(f)) {
            self.stats.unsafe_calls += 1;
            return None;
        }
        self.install(client);
        let Some(values) = self.param_values(client, ours, stmt, finite_params) else {
            self.stats.no_param_sample += 1;
            return None;
        };
        self.stats.checked += 1;
        let params: Vec<Param> = values.iter().map(|v| Param(v.clone())).collect();
        let param_refs: Vec<&(dyn ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();

        let literals = query_literals(sql);
        let mut tx = client
            .transaction()
            .unwrap_or_else(|e| panic!("pg_sanity: BEGIN failed in the nullability check: {e}"));
        tx.batch_execute("SET LOCAL statement_timeout = '5s'; SET LOCAL lock_timeout = '1s'")
            .unwrap_or_else(|e| panic!("pg_sanity: SET LOCAL failed: {e}"));
        let run = ScenarioRun {
            sql,
            stmt,
            checked: &checked,
            values: &values,
            literals: &literals,
        };
        self.current_unseeded.clear();
        self.current_errors.clear();
        let executions = self.stats.executions;
        if let Some(divergence) = self.check_scenarios(&mut tx, ours, &run, &param_refs) {
            return Some(divergence);
        }
        self.check_coverage(&mut tx, sql, self.stats.executions - executions)
    }

    /// Count the check that just ran as `read_unseeded` / `never_executed`
    /// (see the module docs), a divergence under `PG_SANITY_STRICT_SEED`.
    fn check_coverage(
        &mut self,
        tx: &mut Transaction<'_>,
        sql: &str,
        executions: u64,
    ) -> Option<Divergence> {
        let read = if self.current_unseeded.is_empty() {
            Vec::new()
        } else {
            read_relations(tx, sql)
        };
        let empty: Vec<String> = read
            .iter()
            .filter_map(|(oid, name)| {
                let skip = self.current_unseeded.get(oid)?;
                Some(format!("{name} (skipped {skip})"))
            })
            .collect();
        let never = executions == 0;
        if !empty.is_empty() {
            self.stats.read_unseeded += 1;
        }
        if never {
            self.stats.never_executed += 1;
        }
        if !self.strict_seed || (empty.is_empty() && !never) {
            return None;
        }
        let mut message = format!(
            "pg_sanity: the nullability oracle could not check this query over seeded rows \
             (PG_SANITY_STRICT_SEED=1).\nSQL:\n---\n{sql}\n---\n"
        );
        for e in &empty {
            message.push_str(&format!("read a relation the seeder left empty: {e}\n"));
        }
        if never {
            message.push_str("executed in no scenario:\n");
            for e in &self.current_errors {
                message.push_str(&format!("    {e}\n"));
            }
            for (oid, name) in &read {
                if !self.current_unseeded.contains_key(oid) {
                    message.push_str(&format!("read: {name}\n"));
                }
            }
        }
        Some(Divergence {
            kind: DivergenceKind::UnseededRead,
            message,
        })
    }

    /// Parameter values: NULL where the analyzer allows it, a sample of the
    /// type otherwise. `None` without a sample for a NOT NULL parameter:
    /// there is nothing the caller could pass to check against.
    fn param_values(
        &mut self,
        client: &mut Client,
        ours: &AnalyzedQuery,
        stmt: &Statement,
        finite_params: &std::collections::HashSet<u32>,
    ) -> Option<Vec<Option<String>>> {
        let nullable_params: Vec<bool> = ours
            .params
            .iter()
            .map(|p| p.nullable)
            .chain(
                ours.spreads
                    .iter()
                    .flat_map(|s| s.fields.iter().map(|f| f.nullable)),
            )
            .collect();
        let mut values: Vec<Option<String>> = Vec::new();
        for (i, ty) in stmt.params().iter().enumerate() {
            let nullable = nullable_params.get(i).copied().unwrap_or(true);
            if nullable || ty.oid() == 0 {
                values.push(None);
                continue;
            }
            // A parameter the generator binds from a value that can't be
            // infinite gets a finite sample (the adversarial one is).
            let variant = if finite_params.contains(&self.base_type(client, ty.oid())) {
                2
            } else {
                1
            };
            values.push(Some(self.param_text(client, ty.oid(), variant)?));
        }
        Some(values)
    }

    /// The scenarios of [`Self::check`].
    fn check_scenarios(
        &mut self,
        tx: &mut Transaction<'_>,
        ours: &AnalyzedQuery,
        run: &ScenarioRun<'_>,
        param_refs: &[&(dyn ToSql + Sync)],
    ) -> Option<Divergence> {
        let ScenarioRun {
            sql,
            stmt,
            checked,
            values,
            literals,
        } = *run;
        let mut seeded: Vec<(&str, SeedPlan)> = Vec::new();
        for (scenario, mode) in SCENARIOS {
            if mode > 0 {
                let plan = self.seed(tx, mode, literals);
                for skip in &plan.skips {
                    *self.stats.seed_skips.entry(skip.clone()).or_default() += 1;
                }
                self.stats.seeded.extend(plan.inserts.iter().cloned());
                self.current_unseeded.extend(plan.unseeded.iter().cloned());
                *self
                    .stats
                    .seeded_rows
                    .entry(scenario.to_owned())
                    .or_default() += plan.inserts.len() as u64;
                // Nothing added (no table has mixed or boundary rows): the
                // data is the previous scenario's, already checked.
                let unchanged = mode >= 3 && plan.inserts.is_empty();
                seeded.push((scenario, plan));
                if unchanged {
                    continue;
                }
            }
            let rows = {
                let mut sp = tx
                    .transaction()
                    .unwrap_or_else(|e| panic!("pg_sanity: SAVEPOINT failed: {e}"));
                let rows = sp
                    .bind(stmt, param_refs)
                    .and_then(|portal| sp.query_portal(&portal, MAX_ROWS));
                // Dropping `sp` rolls the statement's own effects back, so
                // the next scenario starts from the seeded rows alone.
                rows
            };
            let rows = match rows {
                Ok(rows) => rows,
                Err(e) => {
                    self.current_errors
                        .push(format!("{scenario}: {}", super::render_pg_error(&e)));
                    self.stats.exec_errors += 1;
                    let code = e.code().map_or("(no SQLSTATE)", |c| c.code());
                    *self
                        .stats
                        .exec_error_codes
                        .entry(code.to_owned())
                        .or_default() += 1;
                    continue;
                }
            };
            self.stats.executions += 1;
            *self
                .stats
                .scenario_executions
                .entry(scenario.to_owned())
                .or_default() += 1;
            if let Some(divergence) =
                rows_violation(ours, checked, &rows, sql, scenario, values, &seeded)
            {
                return Some(divergence);
            }
        }
        // Rows breaking a NOT VALID constraint, and rows a deferrable
        // constraint lets stand until COMMIT (see the module docs).
        if let Some(divergence) =
            self.check_not_valid(tx, ours, sql, stmt, checked, values, param_refs)
        {
            return Some(divergence);
        }
        self.check_deferred(tx, ours, sql, stmt, checked, values, param_refs)
    }

    /// This generation's `NOT VALID` / deferrable parts (see
    /// [`UnvalidatedParts`]), built once from the mirror's catalog.
    fn unvalidated_parts(&mut self, tx: &mut Transaction<'_>) -> UnvalidatedParts {
        if let Some(parts) = &self.unvalidated {
            return parts.clone();
        }
        let quote = typedpg_core::quote_identifier;
        let qualified = |schema: &str, table: &str| format!("{}.{}", quote(schema), quote(table));
        let drops = text_rows(
            tx,
            "SELECT n.nspname, c.relname, con.conname FROM pg_catalog.pg_constraint con \
             JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE con.conrelid <> 0 AND con.conenforced AND NOT con.convalidated \
               AND con.conislocal AND con.coninhcount = 0 \
               AND con.contype IN ('c', 'n') AND c.relkind IN ('r', 'p') \
               AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
               AND n.nspname NOT LIKE 'pg_%'",
            3,
        )
        .iter()
        .map(|r| {
            format!(
                "ALTER TABLE {} DROP CONSTRAINT {}",
                qualified(&r[0], &r[1]),
                quote(&r[2])
            )
        })
        .collect();
        // The validated, inherited-only copies of those constraints: a
        // CHECK merges by name, a NOT NULL by column. Added back to an
        // outer partition first, recursing into its own; a copy already
        // there makes the next ADD fail, harmlessly (`try_execute`).
        let restores = text_rows(
            tx,
            "WITH RECURSIVE anc(rel, ancestor, depth) AS ( \
               SELECT inhrelid, inhparent, 1 FROM pg_catalog.pg_inherits \
               UNION ALL \
               SELECT a.rel, i.inhparent, a.depth + 1 FROM anc a \
               JOIN pg_catalog.pg_inherits i ON i.inhrelid = a.ancestor) \
             SELECT n.nspname, c.relname, con.conname, \
                    pg_catalog.pg_get_constraintdef(con.oid) \
             FROM pg_catalog.pg_constraint con \
             JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE con.contype IN ('c', 'n') AND con.conenforced AND con.convalidated \
               AND NOT con.conislocal AND con.coninhcount > 0 \
               AND EXISTS (SELECT 1 FROM anc a \
                 JOIN pg_catalog.pg_constraint pc ON pc.conrelid = a.ancestor \
                 WHERE a.rel = con.conrelid AND pc.contype = con.contype \
                   AND pc.conenforced AND NOT pc.convalidated \
                   AND pc.conislocal AND pc.coninhcount = 0 \
                   AND CASE WHEN con.contype = 'c' THEN pc.conname = con.conname \
                       ELSE (SELECT attname FROM pg_catalog.pg_attribute \
                             WHERE attrelid = pc.conrelid AND attnum = pc.conkey[1]) \
                          = (SELECT attname FROM pg_catalog.pg_attribute \
                             WHERE attrelid = con.conrelid AND attnum = con.conkey[1]) END) \
               AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
               AND n.nspname NOT LIKE 'pg_%' \
             ORDER BY (SELECT max(depth) FROM anc a WHERE a.rel = con.conrelid), \
                      n.nspname, c.relname, con.conname",
            4,
        )
        .iter()
        .map(|r| {
            format!(
                "ALTER TABLE {} ADD CONSTRAINT {} {}",
                qualified(&r[0], &r[1]),
                quote(&r[2]),
                r[3]
            )
        })
        .collect();
        // One orphan row per NOT VALID / deferrable foreign key: a child
        // row pointed at a parent key no parent row holds (max + 1 for
        // numbers, dates and timestamps; the greatest text value with a
        // suffix, which no stored value reaches; a fresh uuid). Skipped
        // when a validated, non-deferrable key on the same columns would
        // be broken by the same update, when the child is not a plain
        // table (a partitioned parent's ctid does not address its rows),
        // or when a key column's type has no such sentinel.
        let fk_orphans = |tx: &mut Transaction<'_>, deferred: bool| -> Vec<String> {
            let rows = text_rows(
                tx,
                &format!(
                    "SELECT cn.nspname, ch.relname, pn.nspname, p.relname, \
                       (SELECT string_agg(ca.attname || chr(31) || pa.attname || chr(31) \
                                           || pt.typname, chr(30) ORDER BY co.ord) \
                        FROM pg_catalog.unnest( \
                               pg_catalog.string_to_array(trim(both '{{}}' from con.conkey::text), ' ')::pg_catalog.int4[]) \
                             WITH ORDINALITY AS co(cat, ord) \
                        JOIN pg_catalog.unnest( \
                               pg_catalog.string_to_array(trim(both '{{}}' from con.confkey::text), ' ')::pg_catalog.int4[]) \
                             WITH ORDINALITY AS po(pat, ord) ON po.ord = co.ord \
                        JOIN pg_catalog.pg_attribute ca \
                          ON ca.attrelid = ch.oid AND ca.attnum = co.cat \
                        JOIN pg_catalog.pg_attribute pa \
                          ON pa.attrelid = p.oid AND pa.attnum = po.pat \
                        JOIN pg_catalog.pg_type pt ON pt.oid = pa.atttypid) AS pairs, \
                       (EXISTS (SELECT 1 FROM pg_catalog.pg_constraint v \
                               WHERE v.conrelid = con.conrelid AND v.contype = 'f' \
                                 AND v.conenforced AND v.convalidated \
                                 AND NOT v.condeferrable \
                                 AND v.conkey = con.conkey \
                                 AND v.confrelid = con.confrelid \
                                 AND v.oid <> con.oid))::text AS also_validated, \
                       ch.relkind::text AS child_kind \
                     FROM pg_catalog.pg_constraint con \
                     JOIN pg_catalog.pg_class ch ON ch.oid = con.conrelid \
                     JOIN pg_catalog.pg_namespace cn ON cn.oid = ch.relnamespace \
                     JOIN pg_catalog.pg_class p ON p.oid = con.confrelid \
                     JOIN pg_catalog.pg_namespace pn ON pn.oid = p.relnamespace \
                     WHERE con.contype = 'f' AND con.conenforced AND con.conislocal \
                       AND con.coninhcount = 0 \
                       AND cn.nspname NOT IN ('pg_catalog', 'information_schema') \
                       AND pn.nspname NOT IN ('pg_catalog', 'information_schema') \
                       AND cn.nspname NOT LIKE 'pg_%' AND pn.nspname NOT LIKE 'pg_%' \
                       AND {}",
                    if deferred {
                        "con.condeferrable"
                    } else {
                        "NOT con.convalidated"
                    }
                ),
                7,
            );
            let mut out = Vec::new();
            for r in &rows {
                if r[5] == "true" || r[6] != "r" {
                    continue;
                }
                let child = qualified(&r[0], &r[1]);
                let parent = qualified(&r[2], &r[3]);
                let mut sets: Vec<String> = Vec::new();
                let mut first_col: Option<String> = None;
                let mut usable = true;
                for pair in r[4].split('\u{1e}') {
                    let fields: Vec<&str> = pair.split('\u{1f}').collect();
                    if fields.len() != 3 {
                        usable = false;
                        break;
                    }
                    let (child_col, parent_col, typname) = (fields[0], fields[1], fields[2]);
                    let pcol = format!("p.{}", quote(parent_col));
                    let sentinel = match typname {
                        "int2" | "int4" | "int8" => {
                            format!("(SELECT max({pcol}) + 1 FROM {parent} p)")
                        }
                        "float4" | "float8" | "numeric" => {
                            format!("(SELECT max({pcol}) * 2 + 1 FROM {parent} p)")
                        }
                        "text" | "varchar" | "bpchar" | "name" => format!(
                            "(SELECT max({pcol}::pg_catalog.text) \
                              || 'typedpg-no-such-parent' FROM {parent} p)"
                        ),
                        "date" => format!("(SELECT max({pcol}) + 1 FROM {parent} p)"),
                        "timestamp" | "timestamptz" => {
                            format!("(SELECT max({pcol}) + interval '1 day' FROM {parent} p)")
                        }
                        "uuid" => "(SELECT gen_random_uuid())".to_owned(),
                        _ => {
                            usable = false;
                            break;
                        }
                    };
                    first_col.get_or_insert_with(|| quote(child_col));
                    sets.push(format!("{} = {sentinel}", quote(child_col)));
                }
                if usable && !sets.is_empty() {
                    // first_col was just set from the first pair.
                    let first = first_col.unwrap_or_default();
                    out.push(format!(
                        "UPDATE {child} SET {} WHERE ctid = \
                         (SELECT ctid FROM {child} WHERE {first} IS NOT NULL LIMIT 1)",
                        sets.join(", ")
                    ));
                }
            }
            out
        };
        let fk_orphans_not_valid = fk_orphans(tx, false);
        let fk_orphans_deferred = fk_orphans(tx, true);
        let duplicates = text_rows(
            tx,
            "SELECT n.nspname, c.relname FROM pg_catalog.pg_index i \
             JOIN pg_catalog.pg_class c ON c.oid = i.indrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE NOT i.indimmediate AND i.indisunique AND c.relkind IN ('r', 'p') \
               AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
               AND n.nspname NOT LIKE 'pg_%' \
             GROUP BY n.nspname, c.relname",
            2,
        )
        .iter()
        .map(|r| {
            let table = qualified(&r[0], &r[1]);
            format!("INSERT INTO {table} SELECT * FROM {table} LIMIT 1")
        })
        .collect();
        let parts = UnvalidatedParts {
            drops,
            restores,
            fk_orphans_not_valid,
            fk_orphans_deferred,
            duplicates,
        };
        self.unvalidated = Some(parts.clone());
        parts
    }

    /// The `not-valid` scenario (see the module docs): rows breaking the
    /// tables' `NOT VALID` constraints, in a savepoint rolled back after.
    #[allow(clippy::too_many_arguments)]
    fn check_not_valid(
        &mut self,
        tx: &mut Transaction<'_>,
        ours: &AnalyzedQuery,
        sql: &str,
        stmt: &Statement,
        checked: &[bool],
        values: &[Option<String>],
        param_refs: &[&(dyn ToSql + Sync)],
    ) -> Option<Divergence> {
        let parts = self.unvalidated_parts(tx);
        if parts.drops.is_empty() && parts.fk_orphans_not_valid.is_empty() {
            return None;
        }
        let mut sp = tx.transaction().ok()?;
        sp.batch_execute("SET LOCAL session_replication_role = replica")
            .ok()?;
        for drop in &parts.drops {
            try_execute(&mut sp, drop);
        }
        for restore in &parts.restores {
            try_execute(&mut sp, restore);
        }
        let mut seeded: Vec<(&str, SeedPlan)> = Vec::new();
        for mode in [1, 2] {
            let plan = seed_fresh(&mut sp, mode)?;
            *self
                .stats
                .seeded_rows
                .entry("not-valid".to_owned())
                .or_default() += plan.inserts.len() as u64;
            seeded.push(("not-valid", plan));
        }
        for orphan in &parts.fk_orphans_not_valid {
            try_execute(&mut sp, orphan);
        }
        self.run_and_check(
            &mut sp,
            ours,
            sql,
            stmt,
            checked,
            values,
            param_refs,
            "not-valid",
            &seeded,
        )
    }

    /// The `deferred` scenario (see the module docs): under
    /// `SET CONSTRAINTS ALL DEFERRED`, rows a deferrable constraint lets
    /// stand until COMMIT, in a savepoint rolled back after.
    #[allow(clippy::too_many_arguments)]
    fn check_deferred(
        &mut self,
        tx: &mut Transaction<'_>,
        ours: &AnalyzedQuery,
        sql: &str,
        stmt: &Statement,
        checked: &[bool],
        values: &[Option<String>],
        param_refs: &[&(dyn ToSql + Sync)],
    ) -> Option<Divergence> {
        let parts = self.unvalidated_parts(tx);
        if parts.fk_orphans_deferred.is_empty() && parts.duplicates.is_empty() {
            return None;
        }
        let mut sp = tx.transaction().ok()?;
        // Plain SET CONSTRAINTS (it is transaction-scoped by definition;
        // the savepoint's rollback at the scenario's end undoes it with
        // the rest, and the outer transaction rolls back anyway).
        sp.batch_execute("SET CONSTRAINTS ALL DEFERRED").ok()?;
        let mut seeded: Vec<(&str, SeedPlan)> = Vec::new();
        for mode in [1, 2] {
            let plan = seed_fresh(&mut sp, mode)?;
            *self
                .stats
                .seeded_rows
                .entry("deferred".to_owned())
                .or_default() += plan.inserts.len() as u64;
            seeded.push(("deferred", plan));
        }
        for orphan in &parts.fk_orphans_deferred {
            try_execute(&mut sp, orphan);
        }
        for duplicate in &parts.duplicates {
            try_execute(&mut sp, duplicate);
        }
        self.run_and_check(
            &mut sp, ours, sql, stmt, checked, values, param_refs, "deferred", &seeded,
        )
    }

    /// Run the query in `sp` (the extra scenarios' savepoint, rolled
    /// back by its drop) and check its rows' promises.
    #[allow(clippy::too_many_arguments)]
    fn run_and_check(
        &mut self,
        sp: &mut Transaction<'_>,
        ours: &AnalyzedQuery,
        sql: &str,
        stmt: &Statement,
        checked: &[bool],
        values: &[Option<String>],
        param_refs: &[&(dyn ToSql + Sync)],
        scenario: &str,
        seeded: &[(&str, SeedPlan)],
    ) -> Option<Divergence> {
        let rows = match sp
            .bind(stmt, param_refs)
            .and_then(|portal| sp.query_portal(&portal, MAX_ROWS))
        {
            Ok(rows) => rows,
            Err(e) => {
                self.current_errors
                    .push(format!("{scenario}: {}", super::render_pg_error(&e)));
                self.stats.exec_errors += 1;
                let code = e.code().map_or("(no SQLSTATE)", |c| c.code());
                *self
                    .stats
                    .exec_error_codes
                    .entry(code.to_owned())
                    .or_default() += 1;
                return None;
            }
        };
        self.stats.executions += 1;
        *self
            .stats
            .scenario_executions
            .entry(scenario.to_owned())
            .or_default() += 1;
        rows_violation(ours, checked, &rows, sql, scenario, values, seeded)
    }

    /// Execute the query as written (`original`) and as simplified, both
    /// prepared, over the adversarial scenarios, and return a divergence
    /// when the simplified one leaves the tables it writes to with other
    /// contents, or returns other rows — as multisets; in
    /// order, too, of the outermost ORDER BY's keys when they are output
    /// columns — or another row count, or fails where the original
    /// doesn't. The original failing is fine: a rewrite may evaluate less.
    ///
    /// What differs between two runs of one statement is not compared
    /// (the lint oracle has the same blind spots, see [`lint`]): every
    /// sequence is set back before each run (they aren't transactional, so
    /// an identity or serial column would differ), rows a `LIMIT`,
    /// `OFFSET` or `DISTINCT ON` picks arbitrarily are compared by their
    /// count ([`row_comparison`]), and the results of a query calling a
    /// volatile function ([`nondeterministic`]) are only compared where
    /// they agree.
    pub(super) fn equivalence(
        &mut self,
        client: &mut Client,
        catalog: &crate::PgCatalog,
        original: (&str, &Statement),
        simplified: (&str, &Statement),
        ours: &AnalyzedQuery,
        finite_params: &std::collections::HashSet<u32>,
    ) -> Option<Divergence> {
        if !self.enabled || !is_executable(original.0) {
            return None;
        }
        let lower = original.0.to_ascii_lowercase();
        if UNSAFE_CALLS.iter().any(|f| lower.contains(f)) {
            return None;
        }
        // A volatile call's values differ between the two runs: results
        // that differ then prove nothing (the simplified query failing
        // where the written one runs still does).
        let volatile = nondeterministic(original.0) || nondeterministic(simplified.0);
        // Rows a nested LIMIT picks change even the row count with the plan.
        if lint::picks_rows_below(original.0) {
            return None;
        }
        self.install(client);
        let Some(values) = self.param_values(client, ours, original.1, finite_params) else {
            self.stats.equivalence_no_param_sample += 1;
            return None;
        };
        self.stats.equivalence_checked += 1;
        let params: Vec<Param> = values.iter().map(|v| Param(v.clone())).collect();
        let param_refs: Vec<&(dyn ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        let rows = row_comparison(catalog, original.0, ours);
        if matches!(rows, Rows::Count | Rows::ReturnedCount) {
            self.stats.equivalence_counts_only += 1;
        }
        let mut targets = written_tables(original.0);
        targets.extend(written_tables(simplified.0));
        targets.sort();
        targets.dedup();
        let literals = query_literals(original.0);

        let mut tx = client
            .transaction()
            .unwrap_or_else(|e| panic!("pg_sanity: BEGIN failed in the equivalence check: {e}"));
        tx.batch_execute("SET LOCAL statement_timeout = '5s'; SET LOCAL lock_timeout = '1s'")
            .unwrap_or_else(|e| panic!("pg_sanity: SET LOCAL failed: {e}"));
        let mut seeded: Vec<(&str, SeedPlan)> = Vec::new();
        for (scenario, mode) in SCENARIOS {
            if mode > 0 {
                let plan = self.seed(&mut tx, mode, &literals);
                let unchanged = mode >= 3 && plan.inserts.is_empty();
                seeded.push((scenario, plan));
                if unchanged {
                    continue;
                }
            }
            // Both start from the sequences' values the seeding left.
            let restore = sequence_state(&mut tx);
            let written = run(&mut tx, original.1, &param_refs, &targets);
            restore_sequences(&mut tx, restore.as_deref());
            let sent = run(&mut tx, simplified.1, &param_refs, &targets);
            let problem = match (&written.0, &sent.0) {
                (Outcome::Failed(_), _) => None,
                (_, Outcome::Failed(e)) => Some(format!("the simplified query fails: {e}")),
                _ => {
                    match result_difference(
                        (&written.0, &written.1),
                        (&sent.0, &sent.1),
                        &rows,
                        NAMES,
                    ) {
                        Difference::Differs(_) if volatile => {
                            self.stats.equivalence_volatile += 1;
                            None
                        }
                        Difference::Differs(problem) => {
                            self.stats.equivalence_compared += 1;
                            Some(problem)
                        }
                        Difference::Same => {
                            self.stats.equivalence_compared += 1;
                            None
                        }
                        Difference::Uncompared => None,
                    }
                }
            };
            if let Some(problem) = problem {
                let (params, seeding) = repro(&values, &seeded);
                return Some(Divergence {
                    kind: DivergenceKind::Simplification,
                    message: format!(
                        "pg_sanity: simplification changes the result: {problem}\n\
                         written:\n---\n{}\n---\nsimplified:\n---\n{}\n---\n\
                         scenario: {scenario}\nparams: {params}\nseeding:\n{seeding}",
                        original.0, simplified.0
                    ),
                });
            }
        }
        None
    }

    /// Create the seeding helpers in the query session (once).
    pub(super) fn install(&mut self, client: &mut Client) {
        if !self.installed {
            client
                .batch_execute(SEED_SQL)
                .unwrap_or_else(|e| panic!("pg_sanity: installing seed.sql failed: {e:?}"));
            self.installed = true;
        }
    }

    /// Seed one fully filled row per table (as the superuser running `tx`)
    /// for the role oracle's second execution, which reaches the checks only
    /// rows run (a row trigger, a CHECK constraint, a generated expression).
    /// Returns whether anything was inserted.
    pub(super) fn seed_for_role(&mut self, tx: &mut Transaction<'_>) -> bool {
        if !self.enabled {
            return false;
        }
        !self.seed(tx, 2, &[]).inserts.is_empty()
    }

    /// Seed the rows of `mode` (the `bounds` mode trying the query's
    /// `literals` too), replaying this generation's plan when there is one.
    fn seed(&mut self, tx: &mut Transaction<'_>, mode: i32, literals: &[String]) -> SeedPlan {
        let literals: Vec<String> = if mode == BOUNDS_MODE {
            literals.to_vec()
        } else {
            Vec::new()
        };
        let key = (self.schema_gen, mode, literals);
        if let Some(plan) = self.plans.get(&key) {
            if plan.inserts.is_empty() {
                return plan.clone();
            }
            let mut sp = tx
                .transaction()
                .unwrap_or_else(|e| panic!("pg_sanity: SAVEPOINT failed: {e}"));
            if sp.batch_execute(&plan.inserts.join(";\n")).is_ok() {
                sp.commit()
                    .unwrap_or_else(|e| panic!("pg_sanity: RELEASE SAVEPOINT failed: {e}"));
                return plan.clone();
            }
            // The replay hit something new (a sequence past a CHECK's
            // range…): rebuild the plan.
        }
        let mut sp = tx
            .transaction()
            .unwrap_or_else(|e| panic!("pg_sanity: SAVEPOINT failed: {e}"));
        let plan = match sp.query(
            "SELECT kind, detail FROM pg_temp.typedpg_seed($1, $2)",
            &[&mode, &key.2],
        ) {
            Ok(rows) => {
                let plan = SeedPlan::from_rows(&rows);
                sp.commit()
                    .unwrap_or_else(|e| panic!("pg_sanity: RELEASE SAVEPOINT failed: {e}"));
                plan
            }
            Err(e) => SeedPlan {
                inserts: Vec::new(),
                skips: vec![format!(
                    "(every table): typedpg_seed failed: {}",
                    super::render_pg_error(&e)
                )],
                unseeded: Vec::new(),
            },
        };
        self.plans.insert(key, plan.clone());
        plan
    }

    /// The text form of a sample value of type `oid`, if it has one.
    /// The type a domain `oid` is over (in the mirror: its OIDs for the
    /// schema's types aren't the analyzer's), or `oid` itself.
    fn base_type(&mut self, client: &mut Client, oid: u32) -> u32 {
        client
            .query_one(
                &format!(
                    "WITH RECURSIVE d(oid, base) AS (
                         SELECT oid, typbasetype FROM pg_catalog.pg_type WHERE oid = {oid}::pg_catalog.oid
                         UNION ALL
                         SELECT t.oid, t.typbasetype FROM pg_catalog.pg_type t JOIN d ON t.oid = d.base)
                     SELECT oid::pg_catalog.int8 FROM d WHERE base = 0"
                ),
                &[],
            )
            .ok()
            .and_then(|row| row.try_get::<_, i64>(0).ok())
            .and_then(|o| u32::try_from(o).ok())
            .unwrap_or(oid)
    }

    /// A non-NULL sample of each parameter's type, `None` when one has no
    /// sample (or its type is unknown).
    pub(super) fn sample_params(
        &mut self,
        client: &mut Client,
        stmt: &Statement,
    ) -> Option<Vec<Param>> {
        self.install(client);
        stmt.params()
            .iter()
            .map(|ty| {
                (ty.oid() != 0)
                    .then(|| self.param_text(client, ty.oid(), 1))
                    .flatten()
                    .map(|text| Param(Some(text)))
            })
            .collect()
    }

    fn param_text(&mut self, client: &mut Client, oid: u32, variant: i32) -> Option<String> {
        let key = (self.schema_gen, oid, variant);
        if let Some(v) = self.param_texts.get(&key) {
            return v.clone();
        }
        let v = client
            .query_one(
                &format!("SELECT pg_temp.typedpg_param_text({oid}::pg_catalog.oid, {variant})"),
                &[],
            )
            .ok()
            .and_then(|row| row.get::<_, Option<String>>(0));
        self.param_texts.insert(key, v.clone());
        v
    }

    /// Append this server's counters to `$TYPEDPG_SOUNDNESS_STATS`, one
    /// tab-separated line per counter, for `scripts/run-pg-sanity.sh`.
    pub(super) fn write_stats(&self) {
        let Ok(path) = std::env::var("TYPEDPG_SOUNDNESS_STATS") else {
            return;
        };
        let s = &self.stats;
        let mut out = String::new();
        for (name, n) in [
            ("checked", s.checked),
            ("executions", s.executions),
            ("read_unseeded", s.read_unseeded),
            ("never_executed", s.never_executed),
            ("exec_errors", s.exec_errors),
            ("no_promise", s.no_promise),
            ("not_executable", s.not_executable),
            ("unsafe_calls", s.unsafe_calls),
            ("no_param_sample", s.no_param_sample),
            ("equivalence_checked", s.equivalence_checked),
            ("equivalence_compared", s.equivalence_compared),
            ("equivalence_counts_only", s.equivalence_counts_only),
            ("equivalence_volatile", s.equivalence_volatile),
            ("equivalence_no_param_sample", s.equivalence_no_param_sample),
        ] {
            out.push_str(&format!("count\t{name}\t{n}\n"));
        }
        for (scenario, n) in &s.scenario_executions {
            out.push_str(&format!("scenario\t{scenario}\t{n}\n"));
        }
        for (scenario, n) in &s.seeded_rows {
            out.push_str(&format!("seeded\t{scenario}\t{n}\n"));
        }
        for (code, n) in &s.exec_error_codes {
            out.push_str(&format!("error\t{code}\t{n}\n"));
        }
        for skip in s.seed_skips.keys() {
            out.push_str("skip\t");
            out.push_str(&skip.replace(['\n', '\t'], " "));
            out.push('\n');
        }
        // One `write` on an O_APPEND file: lines from concurrent test
        // processes don't interleave.
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(out.as_bytes());
        }
    }
}

/// What the binary value `raw` (`None`: NULL) of result column `col`
/// breaks of what the analysis says of the column: NULL where it isn't
/// nullable (a NULL array element or record field included), or a value
/// outside its refinement — worded as the nullability oracle reports it, a
/// broken refinement ending in `(refinement: <what>)`. For the
/// `deployed_query_breakage` oracle (`typedpg_lint`), which checks what the
/// deployed code's analysis promised against what the new schema returns.
pub fn value_violation(col: &crate::resolve::AnalyzedColumn, raw: Option<&[u8]>) -> Option<String> {
    match raw {
        None if !col.nullable => Some("the value is NULL".to_owned()),
        None => None,
        Some(bytes) => inner_violation(&col.pg_type, bytes).or_else(|| {
            refinement_violation(&col.pg_type, &col.refinement, bytes)
                .or_else(|| elem_refinement_violation(&col.pg_type, &col.elem_refinement, bytes))
                .or_else(|| field_refinement_violation(&col.pg_type, bytes))
        }),
    }
}

/// The first promise `rows` break: a value the analysis said non-NULL
/// (or refined) that isn't, rendered for `scenario`.
fn rows_violation(
    ours: &AnalyzedQuery,
    checked: &[bool],
    rows: &[postgres::Row],
    sql: &str,
    scenario: &str,
    values: &[Option<String>],
    seeded: &[(&str, SeedPlan)],
) -> Option<Divergence> {
    for (r, row) in rows.iter().enumerate() {
        for (i, col) in ours.columns.iter().enumerate() {
            if !checked.get(i).copied().unwrap_or(false) {
                continue;
            }
            let Ok(Raw(raw)) = row.try_get::<_, Raw>(i) else {
                continue;
            };
            let problem = match raw {
                None if !col.nullable => {
                    Some((Unsound::Nullability, "the value is NULL".to_owned()))
                }
                None => None,
                Some(bytes) => inner_violation(&col.pg_type, bytes)
                    .map(|p| (Unsound::Nullability, p))
                    .or_else(|| {
                        refinement_violation(&col.pg_type, &col.refinement, bytes)
                            .or_else(|| {
                                elem_refinement_violation(&col.pg_type, &col.elem_refinement, bytes)
                            })
                            .or_else(|| field_refinement_violation(&col.pg_type, bytes))
                            .map(|p| (Unsound::Refinement, p))
                    }),
            };
            if let Some((what, problem)) = problem {
                let message = render(sql, ours, i, r, what, &problem, scenario, values, seeded);
                return Some(Divergence {
                    kind: DivergenceKind::Nullability,
                    message,
                });
            }
        }
    }
    None
}

/// Seed `mode` afresh in `sp` (no cached plan: the constraints the
/// scenario dropped or deferred are gone from the seeder's view too),
/// executing `typedpg_seed`'s own inserts. `None` when it failed: `sp`
/// is aborted then, and the caller abandons the scenario (its drop
/// rolls the savepoint back).
fn seed_fresh(sp: &mut Transaction<'_>, mode: i32) -> Option<SeedPlan> {
    let rows = sp
        .query(
            "SELECT kind, detail FROM pg_temp.typedpg_seed($1, $2)",
            &[&mode, &Vec::<String>::new()],
        )
        .ok()?;
    Some(SeedPlan::from_rows(&rows))
}

/// The relations `sql` reads (OID and name): the scans of PG's generic
/// plan, views and partitions expanded (a DML statement's target only
/// where it is scanned). Nothing when it can't be explained.
fn read_relations(tx: &mut Transaction<'_>, sql: &str) -> Vec<(u32, String)> {
    let Ok(mut sp) = tx.transaction() else {
        return Vec::new();
    };
    let plan = match sp.simple_query(&format!(
        "EXPLAIN (GENERIC_PLAN, VERBOSE, FORMAT JSON) {sql}"
    )) {
        Ok(messages) => messages
            .iter()
            .filter_map(|m| match m {
                postgres::SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
                _ => None,
            })
            .collect::<String>(),
        Err(_) => return Vec::new(),
    };
    sp.query(
        "SELECT DISTINCT c.oid::pg_catalog.int8,
                pg_catalog.quote_ident(s.nspname) || '.' || pg_catalog.quote_ident(c.relname)
         FROM pg_catalog.jsonb_path_query($1::pg_catalog.text::pg_catalog.jsonb, 'lax $.**') AS n(node)
         JOIN pg_catalog.pg_class c ON c.oid = CASE
             WHEN pg_catalog.jsonb_typeof(n.node) = 'object'
                  AND n.node ? 'Relation Name' AND n.node ? 'Schema'
                  AND n.node ->> 'Node Type' <> 'ModifyTable'
             THEN pg_catalog.to_regclass(pg_catalog.quote_ident(n.node ->> 'Schema') || '.'
                                         || pg_catalog.quote_ident(n.node ->> 'Relation Name'))
         END
         JOIN pg_catalog.pg_namespace s ON s.oid = c.relnamespace
         ORDER BY 2",
        &[&plan],
    )
    .map(|rows| {
        rows.iter()
            .filter_map(|r| Some((u32::try_from(r.get::<_, i64>(0)).ok()?, r.get(1))))
            .collect()
    })
    .unwrap_or_default()
}

/// Run `sql` in a nested savepoint of `sp`, ignoring failure (the
/// sub-savepoint's rollback undoes a failed statement's abort).
fn try_execute(sp: &mut Transaction<'_>, sql: &str) {
    if let Ok(mut sub) = sp.transaction()
        && sub.batch_execute(sql).is_ok()
    {
        let _ = sub.commit();
    }
}

/// The text columns of `sql`'s rows in `tx`, or nothing when it failed.
fn text_rows(tx: &mut Transaction<'_>, sql: &str, cols: usize) -> Vec<Vec<String>> {
    match tx.query(sql, &[]) {
        Ok(rows) => rows
            .iter()
            .map(|row| {
                (0..cols)
                    .map(|i| row.get::<usize, String>(i))
                    .collect::<Vec<_>>()
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// A result row, each value's raw binary bytes (`None` for NULL).
type Row = Vec<Option<Vec<u8>>>;

/// What running a statement over one scenario gave.
enum Outcome {
    Rows(Vec<Row>),
    /// More than `MAX_ROWS` rows: not compared.
    Truncated,
    /// A statement without output columns: the rows it affected.
    Count(u64),
    Failed(String),
}

/// A table's name and its rows as text, sorted.
type TableContents = (String, Vec<Option<String>>);

/// How the equivalence check names its two statements in a difference.
const NAMES: (&str, &str) = ("written", "simplified");

/// The statements setting every sequence back to its current state, or
/// `None` without sequences. Sequences are not transactional: two
/// statements compared in one transaction start from the same values only
/// when they are set back before the second.
fn sequence_state(tx: &mut Transaction<'_>) -> Option<String> {
    tx.query_one(
        "SELECT pg_catalog.string_agg(pg_catalog.format('SELECT pg_catalog.setval(%L, %s, %s)', \
             pg_catalog.format('%I.%I', schemaname, sequencename), \
             coalesce(last_value, start_value), (last_value IS NOT NULL)::text), '; ') \
         FROM pg_catalog.pg_sequences",
        &[],
    )
    .ok()
    .and_then(|row| row.get::<_, Option<String>>(0))
}

/// Run what [`sequence_state`] returned.
fn restore_sequences(tx: &mut Transaction<'_>, restore: Option<&str>) {
    if let Some(restore) = restore {
        tx.batch_execute(restore).unwrap_or_else(|e| {
            panic!(
                "pg_sanity: restoring the sequences failed: {}",
                super::render_pg_error(&e)
            )
        });
    }
}

/// Whether `sql` calls a function whose value differs between two runs of
/// it in one transaction.
fn nondeterministic(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    [
        "random(",
        "random_normal",
        "clock_timestamp",
        "statement_timestamp",
        "timeofday",
        "gen_random",
        "uuidv",
        "nextval",
        "setval",
        "txid_current",
        "pg_current_xact",
        "pg_backend_pid",
    ]
    .iter()
    .any(|f| lower.contains(f))
}

/// How two results' rows are compared.
enum Rows {
    /// As multisets, and in the order of these output columns.
    All(Option<Vec<usize>>),
    /// By count (and the written tables by their row counts).
    Count,
    /// By count, the written tables in full: an `UPDATE … FROM` or `DELETE
    /// … USING` returns, for a target row several rows of its join match,
    /// the values of whichever of them the plan meets first.
    ReturnedCount,
}

/// How the rows of `sql` (analyzed as `ours`) and of a query that must
/// return the same can be compared. Rows some select picks arbitrarily
/// ([`crate::simplify::picks_rows_arbitrarily`]: a `LIMIT`, `OFFSET` or
/// `DISTINCT ON` whose `ORDER BY` can tie), a `TABLESAMPLE`'s, or a system
/// column's physical value (`ctid`, `xmin`, …) differ between runs: only
/// their count is compared then. So are the rows an `UPDATE … FROM` or
/// `DELETE … USING` returns ([`joined_write`]), the tables it writes
/// compared in full unless the `SET` reads the join.
fn row_comparison(catalog: &crate::PgCatalog, sql: &str, ours: &AnalyzedQuery) -> Rows {
    use typedpg_pg_query::NodeRef;
    let lower = sql.to_ascii_lowercase();
    let physical = ["ctid", "xmin", "xmax", "cmin", "cmax"]
        .iter()
        .any(|c| lower.contains(c));
    let sampled = typedpg_pg_query::parse(sql).map_or(true, |parsed| {
        parsed
            .tree
            .nodes()
            .any(|(n, _)| matches!(n, NodeRef::RangeTableSample(_)))
    });
    if physical || sampled || crate::simplify::picks_rows_arbitrarily(catalog, sql, ours) {
        return Rows::Count;
    }
    match joined_write(sql) {
        Some(true) => Rows::Count,
        Some(false) => Rows::ReturnedCount,
        None => Rows::All(order_keys(sql, ours)),
    }
}

/// Whether `sql` is an `UPDATE … FROM` or a `DELETE … USING`: a target row
/// several rows of the join match is written (deleted, or updated from)
/// once, with whichever of them the plan meets first — what `RETURNING`
/// shows of them is arbitrary. `Some(true)` when an `UPDATE`'s `SET` may
/// read the join's rows too (an unqualified column, or one of a `FROM`
/// item's), so the values written are arbitrary as well.
fn joined_write(sql: &str) -> Option<bool> {
    use typedpg_pg_query::NodeRef;
    use typedpg_pg_query::ast::Node;
    let parsed = typedpg_pg_query::parse(sql).ok()?;
    match parsed.tree.stmts.first()?.stmt.as_ref()? {
        Node::DeleteStmt(d) if !d.using_clause.is_empty() => Some(false),
        Node::UpdateStmt(u) if !u.from_clause.is_empty() => {
            let mut names: Vec<String> = Vec::new();
            for item in u.from_clause.iter().flatten() {
                for (n, _) in item.nodes() {
                    match n {
                        NodeRef::RangeVar(rv) => names.push(
                            rv.alias
                                .as_ref()
                                .map_or_else(|| rv.relname.clone(), |a| a.aliasname.clone()),
                        ),
                        NodeRef::Alias(a) => names.push(a.aliasname.clone()),
                        _ => {}
                    }
                }
            }
            let reads_join = u.target_list.iter().flatten().any(|target| {
                target.nodes().any(|(n, _)| match n {
                    NodeRef::ColumnRef(c) => match c.fields.as_slice() {
                        [_] => true,
                        [Some(Node::String(q)), ..] => names.contains(&q.sval),
                        _ => true,
                    },
                    // A subquery may read them too.
                    NodeRef::SubLink(_) => true,
                    _ => false,
                })
            });
            Some(reads_join)
        }
        _ => None,
    }
}

/// What comparing two results where both statements ran showed.
enum Difference {
    Same,
    Differs(String),
    /// More rows than [`MAX_ROWS`] (and the same tables): not compared.
    Uncompared,
}

/// Compare two statements' results (outcome and the tables they wrote),
/// neither of which failed: the same table contents, row count, and rows
/// as `rows` says. `names` label the two in the message.
fn result_difference(
    (written, written_tables): (&Outcome, &[TableContents]),
    (sent, sent_tables): (&Outcome, &[TableContents]),
    rows: &Rows,
    (a_name, b_name): (&str, &str),
) -> Difference {
    let width = a_name.len().max(b_name.len()) + 1;
    let both = |a: &dyn std::fmt::Debug, b: &dyn std::fmt::Debug| {
        format!(
            "  {:width$} {a:?}\n  {:width$} {b:?}",
            format!("{a_name}:"),
            format!("{b_name}:")
        )
    };
    let tables_differ = match rows {
        Rows::All(_) => written_tables != sent_tables,
        Rows::ReturnedCount => written_tables != sent_tables,
        Rows::Count => written_tables
            .iter()
            .map(|(t, r)| (t, r.len()))
            .ne(sent_tables.iter().map(|(t, r)| (t, r.len()))),
    };
    if tables_differ {
        return Difference::Differs(format!(
            "it leaves other table contents:\n{}",
            both(&written_tables, &sent_tables)
        ));
    }
    match (written, sent) {
        (Outcome::Truncated, _) | (_, Outcome::Truncated) => Difference::Uncompared,
        (Outcome::Count(a), Outcome::Count(b)) if a != b => {
            Difference::Differs(format!("it affects {b} rows, the {a_name} query {a}"))
        }
        (Outcome::Count(_), Outcome::Count(_)) => Difference::Same,
        (Outcome::Rows(a), Outcome::Rows(b)) => {
            let rows_differ = match rows {
                Rows::All(_) => {
                    let (mut sa, mut sb) = (a.clone(), b.clone());
                    sa.sort();
                    sb.sort();
                    sa != sb
                }
                Rows::Count | Rows::ReturnedCount => a.len() != b.len(),
            };
            if rows_differ {
                return Difference::Differs(match rows {
                    Rows::All(_) => format!("it returns other rows:\n{}", both(a, b)),
                    Rows::Count | Rows::ReturnedCount => format!(
                        "it returns {} rows, the {a_name} query {}:\n{}",
                        b.len(),
                        a.len(),
                        both(a, b)
                    ),
                });
            }
            if let Rows::All(Some(keys)) = rows {
                let project = |rows: &[Row]| -> Vec<Row> {
                    rows.iter()
                        .map(|r| keys.iter().map(|&k| r[k].clone()).collect())
                        .collect()
                };
                if project(a) != project(b) {
                    return Difference::Differs(format!(
                        "it returns the rows in another order:\n{}",
                        both(a, b)
                    ));
                }
            }
            Difference::Same
        }
        _ => Difference::Differs("one returns rows, the other a row count".to_owned()),
    }
}

/// A divergence's parameters and seeding, rendered.
fn repro(values: &[Option<String>], seeded: &[(&str, SeedPlan)]) -> (String, String) {
    let params = values
        .iter()
        .enumerate()
        .map(|(i, v)| match v {
            Some(v) => format!("${} = '{v}'", i + 1),
            None => format!("${} = NULL", i + 1),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut seeding = String::new();
    for (name, plan) in seeded {
        seeding.push_str(&format!("  [{name}]\n"));
        for insert in &plan.inserts {
            seeding.push_str(&format!("    {insert};\n"));
        }
    }
    (params, seeding)
}

/// The tables `sql` writes to (its INSERT / UPDATE / DELETE / MERGE
/// targets, in data-modifying CTEs too), as SQL names.
fn written_tables(sql: &str) -> Vec<String> {
    use typedpg_pg_query::NodeRef;
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return Vec::new();
    };
    let mut out: Vec<String> = parsed
        .tree
        .nodes()
        .filter_map(|(n, _)| match n {
            NodeRef::InsertStmt(s) => s.relation.as_ref(),
            NodeRef::UpdateStmt(s) => s.relation.as_ref(),
            NodeRef::DeleteStmt(s) => s.relation.as_ref(),
            NodeRef::MergeStmt(s) => s.relation.as_ref(),
            _ => None,
        })
        .map(|rv| {
            let rel = typedpg_core::quote_identifier(&rv.relname);
            if rv.schemaname.is_empty() {
                rel
            } else {
                format!("{}.{rel}", typedpg_core::quote_identifier(&rv.schemaname))
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Run `stmt` in a savepoint rolled back afterwards, with the contents of
/// `tables` it left (each table's rows as text, sorted) before the
/// rollback.
fn run(
    tx: &mut Transaction<'_>,
    stmt: &Statement,
    params: &[&(dyn ToSql + Sync)],
    tables: &[String],
) -> (Outcome, Vec<TableContents>) {
    let mut sp = tx
        .transaction()
        .unwrap_or_else(|e| panic!("pg_sanity: SAVEPOINT failed: {e}"));
    let outcome = run_in(&mut sp, stmt, params);
    let mut contents = Vec::new();
    if !matches!(outcome, Outcome::Failed(_)) {
        for table in tables {
            let rows = sp
                .query(&format!("SELECT t::pg_catalog.text FROM {table} AS t"), &[])
                .map(|rows| {
                    let mut rows: Vec<Option<String>> = rows.iter().map(|r| r.get(0)).collect();
                    rows.sort();
                    rows
                })
                .unwrap_or_default();
            contents.push((table.clone(), rows));
        }
    }
    (outcome, contents)
}

fn run_in(sp: &mut Transaction<'_>, stmt: &Statement, params: &[&(dyn ToSql + Sync)]) -> Outcome {
    if stmt.columns().is_empty() {
        return match sp.execute(stmt, params) {
            Ok(n) => Outcome::Count(n),
            Err(e) => Outcome::Failed(super::render_pg_error(&e)),
        };
    }
    let rows = sp
        .bind(stmt, params)
        .and_then(|portal| sp.query_portal(&portal, MAX_ROWS + 1));
    match rows {
        Ok(rows) if rows.len() > MAX_ROWS as usize => Outcome::Truncated,
        Ok(rows) => Outcome::Rows(
            rows.iter()
                .map(|row| {
                    (0..row.len())
                        .map(|i| {
                            row.try_get::<_, Raw>(i)
                                .ok()
                                .and_then(|Raw(raw)| raw.map(<[u8]>::to_vec))
                        })
                        .collect()
                })
                .collect(),
        ),
        Err(e) => Outcome::Failed(super::render_pg_error(&e)),
    }
}

/// The output columns the outermost ORDER BY of `sql` sorts by, when
/// every key is one (`ORDER BY 2`, `ORDER BY name` of an output column):
/// the order of their values is then the query's own. `None` without an
/// ORDER BY or with a key that isn't an output column (its ties could come
/// back in any order).
fn order_keys(sql: &str, ours: &AnalyzedQuery) -> Option<Vec<usize>> {
    use typedpg_pg_query::ast::{AConstValue, Node as N};
    let parsed = typedpg_pg_query::parse(sql).ok()?;
    let Some(N::SelectStmt(select)) = parsed.tree.stmts.first()?.stmt.as_ref() else {
        return None;
    };
    if select.sort_clause.is_empty() {
        return None;
    }
    select
        .sort_clause
        .iter()
        .map(|s| {
            let Some(N::SortBy(by)) = s.as_ref() else {
                return None;
            };
            match by.node.as_ref()? {
                N::AConst(c) => match &c.val {
                    Some(AConstValue::Integer(i)) => usize::try_from(i.ival).ok()?.checked_sub(1),
                    _ => None,
                },
                N::ColumnRef(c) => match c.fields.as_slice() {
                    [f] => {
                        let Some(N::String(name)) = f.as_ref() else {
                            return None;
                        };
                        let mut at = ours
                            .columns
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.name == name.sval);
                        match (at.next(), at.next()) {
                            (Some((i, _)), None) => Some(i),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                _ => None,
            }
        })
        .collect()
}

/// Whether `ty` promises something about the inside of a non-NULL value:
/// a non-NULL array element or record field.
fn has_inner_promise(ty: &Type) -> bool {
    match ty {
        Type::Domain { base, .. } => has_inner_promise(base),
        Type::Array {
            element,
            element_nullable,
            ..
        } => *element_nullable == Some(false) || has_inner_promise(element),
        Type::Composite { fields, .. } | Type::AnonymousRecord { fields } => {
            fields.iter().any(|f| {
                !f.nullable
                    || f.refinement != crate::refine::Refinement::NONE
                    || f.elem_refinement != crate::refine::Refinement::NONE
                    || has_inner_promise(&f.ty)
            })
        }
        Type::Basic { .. } | Type::Enum { .. } | Type::Range { .. } => false,
    }
}

/// Whether the role oracle may execute `sql`: [`is_executable`] statements
/// (which are also what EXPLAIN takes), plus CALL, whose procedure's EXECUTE
/// is checked as it runs.
pub(super) fn is_executable_by_role(sql: &str) -> bool {
    !UNSAFE_CALLS.iter().any(|c| sql.contains(c))
        && (is_executable(sql) || is_call(sql) || is_checked_utility(sql))
}

/// Whether `sql` is a utility statement that checks the role's privileges
/// only when it executes (`TRUNCATE`, `LOCK`, `ANALYZE`, `REFRESH
/// MATERIALIZED VIEW`, `SET` / `RESET`): run in the rolled-back transaction,
/// it shows what the role may do.
fn is_checked_utility(sql: &str) -> bool {
    use typedpg_pg_query::ast::Node;
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return false;
    };
    let [raw] = parsed.tree.stmts.as_slice() else {
        return false;
    };
    match raw.stmt.as_ref() {
        Some(
            Node::TruncateStmt(_)
            | Node::LockStmt(_)
            | Node::RefreshMatViewStmt(_)
            | Node::VariableSetStmt(_),
        ) => true,
        Some(Node::VacuumStmt(v)) => !v.is_vacuumcmd,
        _ => false,
    }
}

/// Whether `sql` is a `CALL`, read from the parse tree (a leading comment or
/// whitespace doesn't change it).
fn is_call(sql: &str) -> bool {
    use typedpg_pg_query::ast::Node;
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return false;
    };
    let [raw] = parsed.tree.stmts.as_slice() else {
        return false;
    };
    matches!(raw.stmt.as_ref(), Some(Node::CallStmt(_)))
}

fn is_executable(sql: &str) -> bool {
    use typedpg_pg_query::ast::Node;
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return false;
    };
    let [raw] = parsed.tree.stmts.as_slice() else {
        return false;
    };
    matches!(
        raw.stmt.as_ref(),
        Some(
            Node::SelectStmt(_)
                | Node::InsertStmt(_)
                | Node::UpdateStmt(_)
                | Node::DeleteStmt(_)
                | Node::MergeStmt(_)
        )
    )
}

/// What the binary value `bytes` of type `ty` isn't of what `refinement`
/// says it is.
fn refinement_violation(
    mut ty: &Type,
    refinement: &crate::refine::Refinement,
    bytes: &[u8],
) -> Option<String> {
    while let Type::Domain { base, .. } = ty {
        ty = base;
    }
    if let Some(values) = &refinement.values {
        // `int2send` / … big-endian, `boolsend` a byte, `textsend` /
        // `enum_send` the text.
        let printed = match ty {
            Type::Enum { .. } => std::str::from_utf8(bytes).ok().map(str::to_owned),
            Type::Basic { schema, name, .. } if schema == "pg_catalog" => match name.as_str() {
                "int2" => Some(i16::from_be_bytes(bytes.try_into().ok()?).to_string()),
                "int4" => Some(i32::from_be_bytes(bytes.try_into().ok()?).to_string()),
                "int8" => Some(i64::from_be_bytes(bytes.try_into().ok()?).to_string()),
                "bool" => Some((bytes.first()? != &0).to_string()),
                "text" | "varchar" | "unknown" => {
                    std::str::from_utf8(bytes).ok().map(str::to_owned)
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(v) = printed
            && !values.contains(&v)
        {
            return Some(format!(
                "the value is {v:?}, not one of {values:?} (refinement: values)"
            ));
        }
    }
    let Type::Basic { schema, name, .. } = ty else {
        return None;
    };
    if let Some(range) = &refinement.range
        && schema == "pg_catalog"
    {
        let int: Option<i128> = match name.as_str() {
            "int2" => Some(i16::from_be_bytes(bytes.try_into().ok()?).into()),
            "int4" => Some(i32::from_be_bytes(bytes.try_into().ok()?).into()),
            "int8" => Some(i64::from_be_bytes(bytes.try_into().ok()?).into()),
            _ => None,
        };
        if let Some(v) = int
            && !range.contains(v)
        {
            return Some(format!(
                "the value is {v}, out of {range:?} (refinement: range)"
            ));
        }
    }
    if let Some(bounds) = &refinement.bounds
        && schema == "pg_catalog"
        && let Some(v) = ordered_point(name, bytes)
        && !bounds.contains(v)
    {
        return Some(format!(
            "the value is {v:?}, out of {bounds:?} (refinement: bounds)"
        ));
    }
    if !refinement.finite || schema != "pg_catalog" {
        return None;
    }
    // `date_send` / `timestamp_send` / `interval_send`: the infinities are
    // the extreme values (DATEVAL_NOBEGIN / DT_NOEND, every field of an
    // interval at once).
    let infinite = match name.as_str() {
        "date" => {
            let v = read_i32(bytes, 0)?;
            v == i32::MIN || v == i32::MAX
        }
        "timestamp" | "timestamptz" => {
            let v = i64::from_be_bytes(bytes.get(..8)?.try_into().ok()?);
            v == i64::MIN || v == i64::MAX
        }
        "interval" => {
            let time = i64::from_be_bytes(bytes.get(..8)?.try_into().ok()?);
            let (day, month) = (read_i32(bytes, 8)?, read_i32(bytes, 12)?);
            (time == i64::MIN && day == i32::MIN && month == i32::MIN)
                || (time == i64::MAX && day == i32::MAX && month == i32::MAX)
        }
        _ => false,
    };
    infinite.then(|| "the value is infinite (refinement: finite)".to_string())
}

/// What an element of the binary array `bytes` of type `ty` isn't of what
/// `elements` says every non-NULL element is (at any depth: the elements
/// of a multidimensional array are all listed).
fn elem_refinement_violation(
    mut ty: &Type,
    elements: &crate::refine::Refinement,
    bytes: &[u8],
) -> Option<String> {
    if *elements == crate::refine::Refinement::NONE {
        return None;
    }
    while let Type::Domain { base, .. } = ty {
        ty = base;
    }
    let Type::Array { element, .. } = ty else {
        return None;
    };
    array_elements(bytes)?
        .into_iter()
        .enumerate()
        .find_map(|(k, elem)| {
            let found = refinement_violation(element, elements, elem?)?;
            Some(format!("element [{}]: {found} (elem_refinement)", k + 1))
        })
}

/// What a field of a record inside the binary value `bytes` of type `ty`
/// (the value itself, an array's element, a field's record, at any depth)
/// isn't of what the field's refinements say it is, as a path from the
/// value (`element [2] field "a": …`).
fn field_refinement_violation(ty: &Type, bytes: &[u8]) -> Option<String> {
    match ty {
        Type::Domain { base, .. } => field_refinement_violation(base, bytes),
        Type::Array { element, .. } => {
            if !has_inner_promise(element) {
                return None;
            }
            array_elements(bytes)?
                .into_iter()
                .enumerate()
                .find_map(|(k, elem)| {
                    let found = field_refinement_violation(element, elem?)?;
                    Some(format!("element [{}] {found}", k + 1))
                })
        }
        Type::Composite { fields, .. } | Type::AnonymousRecord { fields } => {
            let values = record_fields(bytes)?;
            if values.len() != fields.len() {
                return None;
            }
            fields.iter().zip(values).find_map(|(field, value)| {
                let b = value?;
                let found = refinement_violation(&field.ty, &field.refinement, b)
                    .or_else(|| elem_refinement_violation(&field.ty, &field.elem_refinement, b))
                    .or_else(|| field_refinement_violation(&field.ty, b))?;
                Some(format!("field \"{}\": {found}", field.name))
            })
        }
        Type::Basic { .. } | Type::Enum { .. } | Type::Range { .. } => None,
    }
}

/// Find a NULL inside the binary value `bytes` of type `ty` where `ty`
/// promises none, as a path from the value (`element [2]`, `field "a"`).
fn inner_violation(ty: &Type, bytes: &[u8]) -> Option<String> {
    match ty {
        Type::Domain { base, .. } => inner_violation(base, bytes),
        Type::Array {
            element,
            element_nullable,
            ..
        } => {
            for (k, elem) in array_elements(bytes)?.into_iter().enumerate() {
                let found = match elem {
                    None if *element_nullable == Some(false) => {
                        Some("is NULL (element_nullable = Some(false))".to_string())
                    }
                    None => None,
                    Some(b) => inner_violation(element, b),
                };
                if let Some(found) = found {
                    return Some(format!("element [{}] {found}", k + 1));
                }
            }
            None
        }
        Type::Composite { fields, .. } | Type::AnonymousRecord { fields } => {
            let values = record_fields(bytes)?;
            if values.len() != fields.len() {
                return None;
            }
            for (field, value) in fields.iter().zip(values) {
                let found = match value {
                    None if !field.nullable => Some("is NULL (nullable = false)".to_string()),
                    None => None,
                    Some(b) => inner_violation(&field.ty, b),
                };
                if let Some(found) = found {
                    return Some(format!("field \"{}\" {found}", field.name));
                }
            }
            None
        }
        Type::Basic { .. } | Type::Enum { .. } | Type::Range { .. } => None,
    }
}

/// The binary value `bytes` of a `numeric`, `date`, `timestamp` or
/// `timestamptz` (type `name`) as a point of its order
/// ([`crate::refine_bounds::OrdPoint`]): `date_send` / `timestamp_send`
/// send the count from 2000-01-01 (the extremes being the infinities),
/// `numeric_send` its base-10000 digits.
fn ordered_point(name: &str, bytes: &[u8]) -> Option<crate::refine_bounds::OrdPoint> {
    use crate::refine_bounds::{Num, OrdPoint};
    let point = |v: i128, min: i128, max: i128| {
        if v == min {
            OrdPoint::NegInfinity
        } else if v == max {
            OrdPoint::Infinity
        } else {
            OrdPoint::Finite(Num::int(v))
        }
    };
    match name {
        "date" => Some(point(
            read_i32(bytes, 0)?.into(),
            i32::MIN.into(),
            i32::MAX.into(),
        )),
        "timestamp" | "timestamptz" => Some(point(
            i64::from_be_bytes(bytes.get(..8)?.try_into().ok()?).into(),
            i64::MIN.into(),
            i64::MAX.into(),
        )),
        "numeric" => {
            let u16_at = |at: usize| -> Option<u16> {
                Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
            };
            let (ndigits, weight, sign) = (u16_at(0)?, u16_at(2)? as i16, u16_at(4)?);
            match sign {
                0xC000 => return Some(OrdPoint::NaN),
                0xD000 => return Some(OrdPoint::Infinity),
                0xF000 => return Some(OrdPoint::NegInfinity),
                _ => {}
            }
            if ndigits == 0 {
                return Some(OrdPoint::Finite(Num::int(0)));
            }
            let mut digits = String::new();
            for i in 0..usize::from(ndigits) {
                digits.push_str(&format!("{:04}", u16_at(8 + 2 * i)?));
            }
            let exp = 4 * (i32::from(weight) - i32::from(ndigits) + 1);
            let minus = if sign == 0x4000 { "-" } else { "" };
            Num::parse(&format!("{minus}{digits}e{exp}")).map(OrdPoint::Finite)
        }
        _ => None,
    }
}

fn read_i32(bytes: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Read a length-prefixed datum at `*at` (length -1 = NULL).
fn read_datum<'a>(bytes: &'a [u8], at: &mut usize) -> Option<Option<&'a [u8]>> {
    let len = read_i32(bytes, *at)?;
    *at += 4;
    if len < 0 {
        return Some(None);
    }
    let len = usize::try_from(len).ok()?;
    let value = bytes.get(*at..*at + len)?;
    *at += len;
    Some(Some(value))
}

/// The elements of a binary array (`array_send`): ndim, has-null flag,
/// element type, a (length, lower bound) pair per dimension, then the
/// elements in row-major order.
fn array_elements(bytes: &[u8]) -> Option<Vec<Option<&[u8]>>> {
    let ndim = usize::try_from(read_i32(bytes, 0)?).ok()?;
    let mut count: usize = if ndim == 0 { 0 } else { 1 };
    for d in 0..ndim {
        count = count.checked_mul(usize::try_from(read_i32(bytes, 12 + d * 8)?).ok()?)?;
    }
    let mut at = 12 + ndim * 8;
    (0..count).map(|_| read_datum(bytes, &mut at)).collect()
}

/// The fields of a binary record (`record_send`): a field count, then each
/// field's type OID and datum.
fn record_fields(bytes: &[u8]) -> Option<Vec<Option<&[u8]>>> {
    let n = usize::try_from(read_i32(bytes, 0)?).ok()?;
    let mut at = 4;
    (0..n)
        .map(|_| {
            at += 4; // field type OID
            read_datum(bytes, &mut at)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render(
    sql: &str,
    ours: &AnalyzedQuery,
    col: usize,
    row: usize,
    what: Unsound,
    problem: &str,
    scenario: &str,
    values: &[Option<String>],
    seeded: &[(&str, SeedPlan)],
) -> String {
    let c = &ours.columns[col];
    let params = if values.is_empty() {
        "(none)".to_string()
    } else {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| match v {
                Some(v) => format!("${} = '{v}'", i + 1),
                None => format!("${} = NULL", i + 1),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut seeding = String::new();
    if seeded.is_empty() {
        seeding.push_str("  (none: the tables as the migrations left them)\n");
    }
    for (name, plan) in seeded {
        seeding.push_str(&format!("  [{name}]\n"));
        for insert in &plan.inserts {
            seeding.push_str(&format!("    {insert};\n"));
        }
        for skip in &plan.skips {
            seeding.push_str(&format!("    skipped {skip}\n"));
        }
    }
    let (kind, inferred) = match what {
        Unsound::Nullability => (
            "nullability",
            if c.nullable { "nullable" } else { "NOT NULL" }.to_owned(),
        ),
        Unsound::Refinement => ("refinement", format!("{:?}", c.refinement)),
    };
    format!(
        "pg_sanity: {kind} unsound: column {col} '{}' ({}) inferred {inferred}, but in result \
         row {} of scenario `{scenario}` {problem}.\n\
         SQL:\n---\n{sql}\n---\n\
         params: {params}\nseeding (cumulative, up to `{scenario}`):\n{seeding}",
        c.name,
        super::qualified_type_name_for_compare(&c.pg_type),
        row + 1,
    )
}

/// Which promise a result value broke.
#[derive(Debug, Clone, Copy)]
enum Unsound {
    Nullability,
    Refinement,
}

/// What [`Soundness::check_scenarios`] runs, besides the parameters.
#[derive(Clone, Copy)]
struct ScenarioRun<'a> {
    sql: &'a str,
    stmt: &'a Statement,
    checked: &'a [bool],
    values: &'a [Option<String>],
    literals: &'a [String],
}

/// The constants written in `sql` (numbers as written, strings unquoted),
/// sorted, distinct, at most [`MAX_LITERALS`]: the `bounds` scenario
/// seeds them and their neighbours, since a refinement often hinges on a
/// value the query compares with.
fn query_literals(sql: &str) -> Vec<String> {
    use typedpg_pg_query::NodeRef;
    use typedpg_pg_query::ast::AConstValue;
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return Vec::new();
    };
    let mut out: Vec<String> = parsed
        .tree
        .nodes()
        .filter_map(|(n, _)| match n {
            NodeRef::AConst(c) => match c.val.as_ref()? {
                AConstValue::Integer(i) => Some(i.ival.to_string()),
                AConstValue::Float(f) => Some(f.fval.clone()),
                AConstValue::String(s) => Some(s.sval.clone()),
                AConstValue::Boolean(_) | AConstValue::BitString(_) => None,
            },
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out.truncate(MAX_LITERALS);
    out
}

/// A result value as raw binary bytes (`None` for NULL), whatever its type.
pub struct Raw<'a>(pub Option<&'a [u8]>);

impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(
        _ty: &PgType,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Raw(Some(raw)))
    }

    fn from_sql_null(_ty: &PgType) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Raw(None))
    }

    fn accepts(_ty: &PgType) -> bool {
        true
    }
}

/// A parameter bound in text format (`Some`), or NULL.
#[derive(Debug)]
pub struct Param(pub Option<String>);

impl ToSql for Param {
    fn to_sql(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                Ok(IsNull::No)
            }
            None => NullParam.to_sql(ty, out),
        }
    }

    fn accepts(_ty: &PgType) -> bool {
        true
    }

    fn encode_format(&self, _ty: &PgType) -> Format {
        Format::Text
    }

    fn to_sql_checked(
        &self,
        ty: &PgType,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        self.to_sql(ty, out)
    }
}

#[cfg(test)]
mod joined_write_tests {
    use super::joined_write;

    #[test]
    fn writes_through_a_join_return_rows_of_an_arbitrary_match() {
        assert_eq!(
            joined_write("DELETE FROM a USING b WHERE a.id = b.id RETURNING *"),
            Some(false)
        );
        assert_eq!(
            joined_write("UPDATE a SET x = 1 FROM b WHERE a.id = b.id RETURNING *"),
            Some(false)
        );
        // The SET reads the join: the values written are arbitrary too.
        assert_eq!(
            joined_write("UPDATE a SET x = b.x FROM b WHERE a.id = b.id"),
            Some(true)
        );
        assert_eq!(
            joined_write("UPDATE a SET x = y FROM b WHERE a.id = b.id"),
            Some(true)
        );
        assert_eq!(
            joined_write("UPDATE a SET x = (SELECT 1) FROM b AS c WHERE a.id = c.id"),
            Some(true)
        );
        assert_eq!(
            joined_write("UPDATE a SET x = a.x + 1 FROM b WHERE a.id = b.id"),
            Some(false)
        );
        // No join.
        assert_eq!(joined_write("UPDATE a SET x = 1 RETURNING *"), None);
        assert_eq!(joined_write("DELETE FROM a RETURNING *"), None);
        assert_eq!(joined_write("SELECT 1"), None);
    }
}
