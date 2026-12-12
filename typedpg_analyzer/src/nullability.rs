//! Nullability propagation through JOINs and expressions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use crate::nonnull::checks::{Clause, Knowledge, RelationChecks, Space};
use crate::nonnull::{Col, Facts, Literal, ValPred};

/// The kind of a join, as far as nullability goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

/// A join whose ON clause is a foreign key's equalities: every row of the
/// referencing (child) side whose key columns are non-NULL has its
/// referenced (parent) row, so the parent side is never null-extended for
/// it. Only a validated, non-deferrable foreign key matches (see
/// `resolve::row_guarantees::fk_follows`).
#[derive(Debug, Clone)]
pub(crate) struct FkMatch {
    /// The parent is the join's left side (else its right side).
    pub parent_is_left: bool,
    /// The child's key columns, with their own NOT NULL.
    pub child_cols: Vec<(Col, bool)>,
    /// They were all non-NULL (and the child not null-extended) where the
    /// join was formed.
    pub child_present: bool,
}

/// One join of this query level's FROM clause: its kind as written, the
/// FROM entries on each side and what its ON clause proves non-NULL.
#[derive(Debug, Clone)]
struct JoinRecord {
    kind: JoinKind,
    left: HashSet<String>,
    right: HashSet<String>,
    on: Facts,
    fk: Option<FkMatch>,
    /// Whether the left / right side always has a row matching each row
    /// of the other (`ON true` to a side that always yields a row): it is
    /// never null-extended.
    always_matches: (bool, bool),
    /// For a FULL join: per side, the columns non-NULL whenever that
    /// side's row is there. Each row has one side or the other.
    full_sides: Option<[Vec<Col>; 2]>,
    /// The entries the planner's strictness test may find its ON clause
    /// forcing non-NULL (see [`crate::nonnull::plan_strict`]).
    on_strict: HashSet<String>,
}

/// This level's joins as the planner's `reduce_outer_joins` leaves them,
/// judged only by the strictness of the quals (see
/// [`NullabilityContext::plan_reduction`]).
#[derive(Debug, Clone, Default)]
pub(crate) struct PlanReduction {
    /// Each join's kind once reduced.
    kinds: Vec<JoinKind>,
    /// The entries forced non-NULL by the quals above each join, as
    /// `reduce_outer_joins_pass2` hands them down to it.
    upper: Vec<HashSet<String>>,
}

/// Where a column's value comes from, as far as this level's facts go:
/// one scan's row (see [`crate::scope::Origin`]).
#[derive(Debug, Clone)]
struct OriginKey {
    scan: u32,
    column: String,
    base_not_null: bool,
}

/// A `JOIN USING` merged column: which join, and its two constituents.
#[derive(Debug, Clone)]
pub(crate) struct Merged {
    pub join: usize,
    /// The constituents, with their own NOT NULL.
    pub left: (Col, bool),
    pub right: (Col, bool),
    /// Whether each constituent was NOT NULL inside the join, where it is
    /// there (a FULL join's merged column is COALESCE of both).
    pub inside_not_null: (bool, bool),
    /// The join qual `l = r` is strict: a joined pair has both non-NULL.
    pub eq_strict: bool,
}

/// The CHECK constraints of a FROM entry and its columns' own NOT NULL.
#[derive(Debug, Clone)]
struct EntryChecks {
    alias: String,
    checks: Rc<RelationChecks>,
    base_not_null: Rc<HashMap<String, bool>>,
}

/// The levels facts hold at: whenever an entry's row is there (ON
/// clauses, CHECK constraints), for every row past WHERE, and where a
/// value is read (HAVING, a WHEN, a FILTER).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Matched,
    Where,
    Local,
}

/// Tracks which table aliases are on the nullable side of an outer JOIN,
/// what the quals evaluated so far prove non-NULL, and whether the current
/// SELECT has a GROUP BY clause.
#[derive(Debug, Clone, Default)]
pub(crate) struct NullabilityContext {
    /// Aliases marked nullable outright (MERGE's RETURNING source).
    nullable_aliases: HashSet<String>,
    /// This level's joins, innermost first (each is recorded after both
    /// of its sides).
    joins: Vec<JoinRecord>,
    /// What the WHERE clause proves — before grouping, so a grouping set
    /// that omits a column still makes it NULL.
    where_facts: Facts,
    /// What holds where the value is read: HAVING (after grouping), a CASE
    /// branch's WHEN or an aggregate's FILTER.
    local_facts: Facts,
    /// The part of `local_facts` HAVING proves: what holds of every row
    /// the level yields, not just the one a value is read for.
    having_facts: Facts,
    /// The columns some grouping set leaves out, before a CASE branch
    /// (`WHEN grouping(g) = 0`) narrowed them for its rows.
    level_grouping_omitted: HashSet<(String, String)>,
    /// Entries some fact above proves not null-extended: the outer joins
    /// with one on their nullable side are reduced (`reduce_outer_joins`).
    forced_rels: HashSet<String>,
    /// `JOIN USING` merged columns, by `(alias, column)`.
    merged: HashMap<Col, Merged>,
    /// The columns of an aliased join (`(a JOIN b) AS j`): the column of
    /// the entry inside each one is (and its own NOT NULL).
    aliased: HashMap<Col, (Col, bool)>,
    /// The CHECK constraints of this level's relations.
    checks: Vec<EntryChecks>,
    /// The base-table scan behind each column passed through unchanged.
    origins: HashMap<Col, OriginKey>,
    /// The entry of this level that scans each scan's table (its home).
    homes: HashMap<u32, String>,
    /// What holds wherever an entry's row is there: a strict
    /// set-returning function's arguments.
    entry_facts: Vec<(String, Facts)>,
    /// Derived by [`Self::recompute`]: per join, whether a join above it
    /// null-extends its rows.
    extended_above: Vec<bool>,
    /// Derived by [`Self::recompute`]: each join's kind once reduced, the
    /// entries on the nullable side of an outer join, what ON clauses
    /// prove whenever their entry's row is there, and what the CHECK
    /// constraints and disjunctions prove at each level.
    final_kinds: Vec<JoinKind>,
    join_nullable: HashSet<String>,
    matched_facts: Facts,
    derived_matched: Facts,
    derived_where: Facts,
    derived_local: Facts,
    /// This level's FULL JOINs no path can implement (by index into
    /// `joins`; see [`Self::unplannable_full_join`]).
    unplannable_full: Vec<(usize, Option<i32>)>,
    /// The entries the planner's strictness test may find the level's
    /// quals (WHERE, and HAVING conjuncts the planner moves there) forcing
    /// non-NULL (see [`crate::nonnull::plan_strict`]).
    plan_quals: HashSet<String>,
    /// Whether the current SELECT has a GROUP BY clause.
    /// When true, each group has ≥1 row, so aggregates with NOT NULL inputs
    /// produce NOT NULL results.
    pub has_group_by: bool,
    /// The query yields its rows only from a non-empty input: a HAVING
    /// that is FALSE for an empty one (`HAVING count(*) > 0`) — so an
    /// aggregate without GROUP BY sees rows.
    pub input_not_empty: bool,
    /// Columns HAVING proves some row of each group left has non-NULL
    /// (`HAVING count(b) > 0`): an aggregate over one, NULL only when no
    /// input is non-NULL (`max(b)`), isn't NULL there.
    pub nonnull_agg_inputs: Vec<Col>,
    /// `(table_alias, column_name)` pairs for columns that are present in
    /// some grouping sets but omitted from others (under `GROUPING SETS`,
    /// `ROLLUP`, or `CUBE`). PG fills these with NULL for the rows of any
    /// grouping set that doesn't include them, so the analyzer must promote
    /// such references to nullable.
    pub grouping_omitted: HashSet<(String, String)>,
    /// Whether any grouping set in the current `GROUP BY` is empty — i.e.
    /// the query carries an "aggregate over the whole input" row. When the
    /// table is empty, that row produces NULL for non-COUNT aggregates, so
    /// they must be reported as nullable even with a `GROUP BY` present.
    /// `ROLLUP(...)` and `CUBE(...)` always include the empty set; explicit
    /// `GROUPING SETS (..., ())` does too.
    pub has_empty_grouping_set: bool,
    /// The select list holds more than one set-returning function call.
    /// PG evaluates them in lockstep (`ProjectSet`) and pads the ones that
    /// run out of rows first with NULL, so every SRF result is nullable.
    pub srfs_in_lockstep: bool,
    /// The frame options (`FRAMEOPTION_*` bits) of each window the SELECT's
    /// WINDOW clause names — what `OVER w` runs over.
    pub window_frames: std::collections::HashMap<String, i32>,
    /// The query may yield a row no row past FROM and WHERE made: an
    /// aggregate query without GROUP BY (or with an empty grouping set)
    /// over an empty input. What WHERE proves of an expression then
    /// doesn't hold for the select list's expressions, and no qual or
    /// constraint ruling every row out makes a value unreachable.
    pub where_exprs_off: bool,
}

impl NullabilityContext {
    /// Mark all aliases from a list as nullable.
    pub fn mark_all_nullable(&mut self, aliases: &[String]) {
        for a in aliases {
            self.nullable_aliases.insert(a.clone());
        }
    }

    /// Record a join of this level: its sides' entries, what its ON
    /// clause proves (facts about entries outside the join are dropped)
    /// and the foreign key its ON clause follows, if any. Returns the
    /// join's index.
    #[allow(clippy::too_many_arguments)]
    pub fn record_join(
        &mut self,
        kind: JoinKind,
        left: &[String],
        right: &[String],
        on: Facts,
        fk: Option<FkMatch>,
        always_matches: (bool, bool),
        full_sides: Option<[Vec<Col>; 2]>,
        on_strict: HashSet<String>,
    ) -> usize {
        let left: HashSet<String> = left.iter().cloned().collect();
        let right: HashSet<String> = right.iter().cloned().collect();
        let sides: HashSet<String> = left.union(&right).cloned().collect();
        self.joins.push(JoinRecord {
            kind,
            left,
            right,
            on: on.restricted_to(&sides),
            fk,
            always_matches,
            full_sides,
            on_strict,
        });
        self.recompute();
        self.joins.len() - 1
    }

    /// Note that join `join`, a FULL JOIN (a node in it at `location`),
    /// has join clauses no merge or hash join can use (see
    /// `resolve::full_join`).
    pub fn note_unplannable_full_join(&mut self, join: usize, location: Option<i32>) {
        self.unplannable_full.push((join, location));
    }

    /// Whether some FULL JOIN noted by [`Self::note_unplannable_full_join`]
    /// is still one once `reduce_outer_joins` reduced the joins with
    /// what the level's quals prove: the planner fails to build it
    /// (`populate_joinrel_with_paths`).
    /// `except`, a join under a qual that may be a constant FALSE, is
    /// skipped (`restriction_is_constant_false`). `Some` of the location
    /// noted with the first one.
    pub fn unplannable_full_join(&self, except: Option<usize>) -> Option<Option<i32>> {
        if self.unplannable_full.is_empty() {
            return None;
        }
        let plan = self.plan_reduction();
        self.unplannable_full
            .iter()
            .find(|&&(j, _)| Some(j) != except && plan.kinds.get(j) == Some(&JoinKind::Full))
            .map(|&(_, location)| location)
    }

    /// Add what the planner's strictness test may find a qual of the level
    /// (WHERE, a HAVING conjunct it moves there) forcing non-NULL.
    pub fn add_plan_quals(&mut self, rels: HashSet<String>) {
        self.plan_quals.extend(rels);
    }

    /// PG's `reduce_outer_joins` over this level's joins, with nothing but
    /// what it reads: the entries the level's quals (`plan_quals`) and each
    /// join's ON (`on_strict`) force non-NULL, handed down the join tree as
    /// `reduce_outer_joins_pass2` does — the quals above an outer join to
    /// its preserved side only, its ON to its nullable side only, nothing
    /// through a FULL join. None of what the nullability inference adds
    /// (foreign keys, CHECK constraints, a side always matching, the
    /// non-strict reasoning of [`crate::nonnull::nonnullable`]) counts: the
    /// planner reduces no join for it.
    pub(crate) fn plan_reduction(&self) -> PlanReduction {
        let n = self.joins.len();
        // Each join's parent: the first join recorded after it whose side
        // holds it (a join is recorded after both of its sides).
        let parent: Vec<Option<(usize, bool)>> = (0..n)
            .map(|i| {
                let j = &self.joins[i];
                let all: HashSet<&String> = j.left.iter().chain(&j.right).collect();
                (i + 1..n).find_map(|p| {
                    let pj = &self.joins[p];
                    if all.iter().all(|a| pj.left.contains(*a)) {
                        Some((p, true))
                    } else if all.iter().all(|a| pj.right.contains(*a)) {
                        Some((p, false))
                    } else {
                        None
                    }
                })
            })
            .collect();
        let mut plan = PlanReduction {
            kinds: vec![JoinKind::Inner; n],
            upper: vec![HashSet::new(); n],
        };
        for i in (0..n).rev() {
            let upper = match parent[i] {
                None => self.plan_quals.clone(),
                Some((p, left)) => self.plan_passed_down(&plan, p, left),
            };
            let j = &self.joins[i];
            let l = j.left.iter().any(|a| upper.contains(a));
            let r = j.right.iter().any(|a| upper.contains(a));
            plan.kinds[i] = match (j.kind, l, r) {
                (JoinKind::Left, _, true) | (JoinKind::Right, true, _) => JoinKind::Inner,
                (JoinKind::Full, true, true) => JoinKind::Inner,
                (JoinKind::Full, true, false) => JoinKind::Left,
                (JoinKind::Full, false, true) => JoinKind::Right,
                (k, _, _) => k,
            };
            plan.upper[i] = upper;
        }
        plan
    }

    /// What `reduce_outer_joins_pass2` hands down from join `p` (reduced
    /// already) to its left (`left`) or right side: an inner join its ON's
    /// constraints and those from above; an outer join those from above to
    /// its preserved side, its ON's to its nullable side; a FULL join
    /// nothing.
    fn plan_passed_down(&self, plan: &PlanReduction, p: usize, left: bool) -> HashSet<String> {
        let on = || self.joins[p].on_strict.clone();
        let upper = || plan.upper[p].clone();
        match (plan.kinds[p], left) {
            (JoinKind::Inner, _) => {
                let mut s = on();
                s.extend(upper());
                s
            }
            (JoinKind::Left, true) | (JoinKind::Right, false) => upper(),
            (JoinKind::Left, false) | (JoinKind::Right, true) => on(),
            (JoinKind::Full, _) => HashSet::new(),
        }
    }

    /// Whether FROM entry `alias` is on the nullable side of an outer join
    /// of this level the planner leaves outer (see
    /// [`Self::plan_reduction`]): `make_outerjoininfo` refuses to lock its
    /// rows.
    pub fn plan_nullable(&self, alias: &str) -> bool {
        let plan = self.plan_reduction();
        self.joins
            .iter()
            .zip(&plan.kinds)
            .any(|(j, kind)| match kind {
                JoinKind::Inner => false,
                JoinKind::Left => j.right.contains(alias),
                JoinKind::Right => j.left.contains(alias),
                JoinKind::Full => j.left.contains(alias) || j.right.contains(alias),
            })
    }

    /// What the constraints `reduce_outer_joins_pass2` hands down to FROM
    /// entry `alias` (a view or subquery the planner may pull up, whose own
    /// outer joins they may then reduce) may force of its columns.
    pub fn plan_reach(&self, alias: &str) -> crate::nonnull::plan_strict::Reach {
        let plan = self.plan_reduction();
        // The innermost join holding it: what that join hands its side.
        let inner = self
            .joins
            .iter()
            .enumerate()
            .find(|(_, j)| j.left.contains(alias) || j.right.contains(alias));
        let reaching = match inner {
            None => self.plan_quals.clone(),
            Some((i, j)) => self.plan_passed_down(&plan, i, j.left.contains(alias)),
        };
        crate::nonnull::plan_strict::Reach::of(alias, &reaching)
    }

    /// The FROM entries of this level a Var of column `col` belongs to
    /// once the planner expanded the join aliases
    /// (`flatten_join_alias_vars`): an aliased join's column is the
    /// column inside; a `JOIN USING` merged column the left one of an inner
    /// or LEFT join, the right one of a RIGHT join, and of a FULL join a
    /// COALESCE of both (no Var).
    pub(crate) fn plan_var_rels(&self, col: &Col) -> Vec<String> {
        self.plan_var_rels_at(col, 0)
    }

    fn plan_var_rels_at(&self, col: &Col, depth: u32) -> Vec<String> {
        if depth > 16 {
            return vec![col.0.clone()];
        }
        if let Some(m) = self.merged.get(col) {
            return match self.joins.get(m.join).map(|j| j.kind) {
                Some(JoinKind::Inner | JoinKind::Left) => {
                    self.plan_var_rels_at(&m.left.0, depth + 1)
                }
                Some(JoinKind::Right) => self.plan_var_rels_at(&m.right.0, depth + 1),
                Some(JoinKind::Full) => Vec::new(),
                None => vec![m.left.0.0.clone(), m.right.0.0.clone()],
            };
        }
        if let Some((inner, _)) = self.aliased.get(col) {
            return self.plan_var_rels_at(inner, depth + 1);
        }
        // The entry, and which of its columns (what a pulled-up subquery's
        // column stands for is its own business).
        vec![
            col.0.clone(),
            crate::nonnull::plan_strict::column_key(&col.0, &col.1),
        ]
    }

    /// The FROM entries behind entry `alias`: itself, or for an aliased
    /// join or a `JOIN USING`'s merged columns, the entries inside.
    pub(crate) fn plan_entry_rels(&self, alias: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (k, (inner, _)) in &self.aliased {
            if k.0 == alias && !out.contains(&inner.0) {
                out.push(inner.0.clone());
            }
        }
        for (k, m) in &self.merged {
            if k.0 == alias {
                for c in [&m.left.0, &m.right.0] {
                    if !out.contains(&c.0) {
                        out.push(c.0.clone());
                    }
                }
            }
        }
        if out.is_empty() {
            out.push(alias.to_owned());
        }
        // The whole row: every column.
        let rows: Vec<String> = out
            .iter()
            .map(|a| crate::nonnull::plan_strict::column_key(a, "*"))
            .collect();
        out.extend(rows);
        out
    }

    /// The index the next join recorded gets.
    pub fn joins_recorded(&self) -> usize {
        self.joins.len()
    }

    /// Record the merged columns of join `join` (`USING` / `NATURAL`): for
    /// each, its `(alias, column)` and its left and right constituents
    /// with their own NOT NULL.
    pub fn record_merged(&mut self, columns: Vec<(Col, Merged)>) {
        self.merged.extend(columns);
    }

    /// Record that column `col` of an aliased join is column `inner` of an
    /// entry inside it.
    pub fn record_aliased(&mut self, col: Col, inner: Col, inner_base_not_null: bool) {
        // Map straight to the innermost column, so no chain (nor a cycle
        // through a reused name, `(t JOIN u) AS t`) is ever followed.
        let target = self
            .aliased
            .get(&inner)
            .cloned()
            .unwrap_or((inner, inner_base_not_null));
        if target.0 != col {
            self.aliased.insert(col, target);
        }
    }

    /// Name entry `from` `to` in everything recorded about it. An entry
    /// hidden for good (`keep_exprs` false) loses the expression facts of
    /// the joins it is in and its own: they name it by the query's text,
    /// which another entry may take up.
    pub fn rename_alias(&mut self, from: &str, to: &str, keep_exprs: bool) {
        let name = |a: String| if a == from { to.to_owned() } else { a };
        let col = |c: Col| if c.0 == from { (to.to_owned(), c.1) } else { c };
        let set = |s: HashSet<String>| s.into_iter().map(name).collect::<HashSet<_>>();
        let cols = |s: HashSet<Col>| s.into_iter().map(col).collect::<HashSet<_>>();
        self.nullable_aliases = set(std::mem::take(&mut self.nullable_aliases));
        self.forced_rels = set(std::mem::take(&mut self.forced_rels));
        let plan_set = |s: HashSet<String>| -> HashSet<String> {
            s.into_iter()
                .map(|a| crate::nonnull::plan_strict::renamed_key(a, from, to))
                .collect()
        };
        self.plan_quals = plan_set(std::mem::take(&mut self.plan_quals));
        for j in &mut self.joins {
            let keep = keep_exprs || !(j.left.contains(from) || j.right.contains(from));
            j.left = set(std::mem::take(&mut j.left));
            j.right = set(std::mem::take(&mut j.right));
            j.on_strict = plan_set(std::mem::take(&mut j.on_strict));
            j.on = std::mem::take(&mut j.on).renamed(from, to, keep);
            if let Some(fk) = &mut j.fk {
                for (c, _) in &mut fk.child_cols {
                    *c = col(std::mem::take(c));
                }
            }
            for side in j.full_sides.iter_mut().flatten() {
                for c in side.iter_mut() {
                    *c = col(std::mem::take(c));
                }
            }
        }
        for f in [
            &mut self.where_facts,
            &mut self.local_facts,
            &mut self.having_facts,
        ] {
            *f = std::mem::take(f).renamed(from, to, true);
        }
        self.level_grouping_omitted = cols(std::mem::take(&mut self.level_grouping_omitted));
        self.grouping_omitted = cols(std::mem::take(&mut self.grouping_omitted));
        for c in &mut self.nonnull_agg_inputs {
            *c = col(std::mem::take(c));
        }
        self.merged = std::mem::take(&mut self.merged)
            .into_iter()
            .map(|(k, mut m)| {
                m.left.0 = col(m.left.0);
                m.right.0 = col(m.right.0);
                (col(k), m)
            })
            .collect();
        self.aliased = std::mem::take(&mut self.aliased)
            .into_iter()
            .map(|(k, (inner, base))| (col(k), (col(inner), base)))
            .collect();
        for e in &mut self.checks {
            if e.alias == from {
                e.alias = to.to_owned();
            }
        }
        self.origins = std::mem::take(&mut self.origins)
            .into_iter()
            .map(|(k, o)| (col(k), o))
            .collect();
        for home in self.homes.values_mut() {
            if home == from {
                *home = to.to_owned();
            }
        }
        for (alias, facts) in &mut self.entry_facts {
            let keep = keep_exprs || alias != from;
            *alias = name(std::mem::take(alias));
            *facts = std::mem::take(facts).renamed(from, to, keep);
        }
        self.recompute();
    }

    /// Register where the columns of entry `alias` come from (their
    /// [`crate::scope::Origin`]s); `home` when the entry is the scan
    /// itself.
    pub fn register_origins(
        &mut self,
        alias: &str,
        columns: &[crate::scope::ScopeColumn],
        home: bool,
    ) {
        for c in columns {
            let Some(o) = &c.origin else {
                continue;
            };
            if home {
                self.homes.insert(o.scan, alias.to_owned());
            }
            self.origins.insert(
                (alias.to_owned(), c.name.clone()),
                OriginKey {
                    scan: o.scan,
                    column: o.column.clone(),
                    base_not_null: o.base_not_null,
                },
            );
        }
    }

    /// Record what holds wherever entry `alias`'s row is there.
    pub fn add_entry_facts(&mut self, alias: &str, facts: Facts) {
        if facts.is_empty() {
            return;
        }
        self.entry_facts.push((alias.to_owned(), facts));
        self.recompute();
    }

    /// Whether join side `side` (its entries) keeps every row of its entry
    /// `p`: `p` alone, or `p` on a side of each join in it that keeps that
    /// side's rows — the preserved side of an outer join, or the child
    /// side of a join that always finds a match there (a foreign key from
    /// it, `ON true` to a side always yielding a row), as written.
    pub fn side_keeps_rows_of(&self, side: &HashSet<String>, p: &str) -> bool {
        // The merged columns of an inner USING join are no entry of a side.
        let real = |s: &HashSet<String>| -> HashSet<String> {
            s.iter()
                .filter(|a| !crate::scope::is_hidden_join_alias(a))
                .cloned()
                .collect()
        };
        let side = real(side);
        if side.len() == 1 && side.contains(p) {
            return true;
        }
        let Some(j) = self
            .joins
            .iter()
            .find(|j| real(&j.left.union(&j.right).cloned().collect()) == side)
        else {
            return false;
        };
        let fk_from = |parent_is_left: bool| {
            j.fk.as_ref()
                .is_some_and(|fk| fk.parent_is_left == parent_is_left && fk.child_present)
        };
        if j.left.contains(p) {
            self.side_keeps_rows_of(&j.left, p)
                && (matches!(j.kind, JoinKind::Left | JoinKind::Full)
                    || j.always_matches.1
                    || fk_from(false))
        } else if j.right.contains(p) {
            self.side_keeps_rows_of(&j.right, p)
                && (matches!(j.kind, JoinKind::Right | JoinKind::Full)
                    || j.always_matches.0
                    || fk_from(true))
        } else {
            false
        }
    }

    /// Register the CHECK constraints of relation entry `alias`, with its
    /// columns' own NOT NULL.
    pub fn register_checks(
        &mut self,
        alias: &str,
        checks: RelationChecks,
        base_not_null: HashMap<String, bool>,
    ) {
        self.checks.push(EntryChecks {
            alias: alias.to_owned(),
            checks: Rc::new(checks),
            base_not_null: Rc::new(base_not_null),
        });
        self.recompute();
    }

    /// `facts` plus the same facts about the entries inside aliased joins,
    /// and what a non-NULL column passed through from a scan's row proves:
    /// that row is there, so the scan's entry of this level (its home) has
    /// that column non-NULL, and so has every NOT NULL column of the same
    /// entry passed through from the same row (`s.id` non-NULL for
    /// `(SELECT a.id, a.v FROM b LEFT JOIN a …) s` makes `s.v` so).
    fn translated(&self, mut facts: Facts) -> Facts {
        // A clause speaks of its entry's columns as the level names them;
        // one about an aliased join's column would have to be renamed to
        // the entry inside it, which this does not do. (None is produced
        // for one: an aliased join is no relation scan.)
        facts
            .clauses
            .retain(|(a, _)| !self.aliased.keys().any(|k| &k.0 == a));
        // A joint clause likewise; and what it proves is only read where
        // WHERE's own facts are (`derive`), never translated elsewhere.
        facts.joint_clauses.clear();
        let mut facts = self.translated_aliases(facts);
        if self.origins.is_empty() {
            return facts;
        }
        let cols: Vec<Col> = facts.columns.iter().cloned().collect();
        for c in cols {
            let Some(o) = self.origins.get(&c) else {
                continue;
            };
            if let Some(home) = self.homes.get(&o.scan)
                && home != &c.0
            {
                facts.rels.insert(home.clone());
                facts.columns.insert((home.clone(), o.column.clone()));
            }
            for (c2, o2) in &self.origins {
                if c2.0 == c.0 && o2.scan == o.scan && o2.base_not_null {
                    facts.columns.insert(c2.clone());
                }
            }
        }
        facts
    }

    /// `facts` plus the same facts about the entries inside aliased joins.
    fn translated_aliases(&self, mut facts: Facts) -> Facts {
        if self.aliased.is_empty() {
            return facts;
        }
        let inner = |c: &Col| self.aliased.get(c).map(|(i, _)| i.clone());
        let cols: Vec<Col> = facts.columns.iter().filter_map(inner).collect();
        for c in cols {
            facts.rels.insert(c.0.clone());
            facts.columns.insert(c);
        }
        let nulls: Vec<Col> = facts.nulls.iter().filter_map(inner).collect();
        facts.nulls.extend(nulls);
        let equals: Vec<(Col, Literal)> = facts
            .equals
            .iter()
            .filter_map(|(c, v)| inner(c).map(|i| (i, v.clone())))
            .collect();
        facts.equals.extend(equals);
        let preds: Vec<(Col, ValPred)> = facts
            .preds
            .iter()
            .filter_map(|(c, p)| inner(c).map(|i| (i, p.clone())))
            .collect();
        for p in preds {
            if !facts.preds.contains(&p) {
                facts.preds.push(p);
            }
        }
        facts
    }

    /// For the lint: record, per top-level `AND` argument of `where_clause`
    /// (about to be added with [`Self::add_where_facts`]), the outer joins
    /// of this level it alone reduces (see
    /// [`crate::pg_catalog::QueryView::nullified_joins`]): joins whose
    /// nullable side holds an entry the conjunct proves not null-extended,
    /// as the joins behave before WHERE — reduced already by a foreign key,
    /// an `ON true` to a row always there or a join above.
    pub(crate) fn note_nullified_joins(
        &self,
        where_clause: &typedpg_pg_query::ast::Node,
        scope: &crate::scope::Scope,
        log: &crate::nonnull::StrictLog,
        snapshot: &crate::pg_catalog::PgCatalog,
    ) {
        use typedpg_pg_query::ast::{BoolExprType, Node};
        let conjuncts: Vec<&Node> = match where_clause {
            Node::BoolExpr(b) if b.boolop == BoolExprType::AndExpr => {
                b.args.iter().flatten().collect()
            }
            n => vec![n],
        };
        let own = crate::nonnull::own_aliases(scope);
        let name = |k: JoinKind| match k {
            JoinKind::Inner => "INNER",
            JoinKind::Left => "LEFT",
            JoinKind::Right => "RIGHT",
            JoinKind::Full => "FULL",
        };
        for c in conjuncts {
            let Some(location) = c.to_ref().location() else {
                continue;
            };
            let facts = self.translated(
                crate::nonnull::nonnullable(Some(c), true, scope, log, snapshot)
                    .restricted_to(&own),
            );
            let mut out = Vec::new();
            for (idx, j) in self.joins.iter().enumerate() {
                let Some(&kind) = self.final_kinds.get(idx) else {
                    continue;
                };
                let forced_in = |side: &HashSet<String>| -> Option<String> {
                    let mut names: Vec<String> = side_with_inner(side, &self.aliased)
                        .into_iter()
                        .filter(|a| facts.rels.contains(a) && !crate::scope::is_hidden_alias(a))
                        .collect();
                    names.sort();
                    names.into_iter().next()
                };
                let (l, r) = (forced_in(&j.left), forced_in(&j.right));
                let reduced = match (kind, &l, &r) {
                    (JoinKind::Left, _, Some(_)) | (JoinKind::Right, Some(_), _) => JoinKind::Inner,
                    (JoinKind::Full, Some(_), Some(_)) => JoinKind::Inner,
                    (JoinKind::Full, Some(_), None) => JoinKind::Left,
                    (JoinKind::Full, None, Some(_)) => JoinKind::Right,
                    (k, _, _) => k,
                };
                if reduced == kind {
                    continue;
                }
                let entry = match kind {
                    JoinKind::Left => r,
                    JoinKind::Right => l,
                    _ => r.or(l),
                };
                if let Some(entry) = entry {
                    out.push(crate::pg_catalog::NullifiedJoin {
                        entry,
                        written: name(j.kind),
                        before: name(kind),
                        reduced: name(reduced),
                    });
                }
            }
            crate::pg_catalog::note_nullified_joins(location, out);
        }
    }

    /// Add what the WHERE clause proves non-NULL.
    pub fn add_where_facts(&mut self, mut facts: Facts) {
        // A joint clause holds past this WHERE and nowhere else (see
        // [`Facts::joint_clauses`]): `translated` drops it, as it does for
        // every other level's facts, so it is kept around it.
        let joint_clauses = std::mem::take(&mut facts.joint_clauses);
        let mut facts = self.translated(facts);
        facts.joint_clauses = joint_clauses;
        self.forced_rels.extend(facts.rels.iter().cloned());
        self.where_facts = std::mem::take(&mut self.where_facts).union(facts);
        self.recompute();
    }

    /// Add what holds where the value is read (HAVING, a WHEN, a FILTER).
    /// Under grouping sets, a column non-NULL as read is so in its row
    /// too, but the other NOT NULL columns of that row a non-NULL column
    /// passed through vouches for ([`Self::translated`]) may be ones the
    /// row's grouping set nulls out.
    pub fn add_local_facts(&mut self, mut facts: Facts) {
        // These hold where a value is read, which after grouping may not be
        // the row's value: a clause mentioning a column a grouping set
        // nulls out is no knowledge of the row's constraints (see
        // [`Self::entry_clauses`]). The ones over a group's own values
        // stay — HAVING's, a WHEN's.
        facts.drop_ungrouped_clauses(&self.grouping_omitted);
        let read: HashSet<Col> = self.translated_aliases(facts.clone()).columns;
        let mut facts = self.translated(facts);
        if !self.grouping_omitted.is_empty() {
            facts
                .columns
                .retain(|c| read.contains(c) || !self.grouping_omitted.contains(c));
        }
        self.forced_rels.extend(facts.rels.iter().cloned());
        self.local_facts = std::mem::take(&mut self.local_facts).union(facts);
        self.recompute();
    }

    /// Add what HAVING proves: it holds of every row of the level.
    pub fn add_having_facts(&mut self, facts: Facts) {
        self.add_local_facts(facts);
        self.having_facts = self.local_facts.clone();
    }

    /// This context for reading other rows of the level than the one a
    /// value is read for — what a window function's arguments are: without
    /// what only holds of this row (a CASE branch's WHEN, the arms of an
    /// AND / OR before it), keeping what holds of every row (WHERE,
    /// HAVING). `None` when nothing is only this row's.
    pub fn for_other_rows(&self) -> Option<NullabilityContext> {
        if self.local_facts == self.having_facts
            && self.grouping_omitted == self.level_grouping_omitted
        {
            return None;
        }
        let mut level = self.clone();
        level.local_facts = self.having_facts.clone();
        level.grouping_omitted = self.level_grouping_omitted.clone();
        level.recompute();
        Some(level)
    }

    /// This context with `facts` holding too, if they say anything.
    pub fn with_local_facts(&self, mut facts: Facts) -> Option<NullabilityContext> {
        // Held where a value is read, not of every row of the level (see
        // [`Self::add_local_facts`]): a clause is kept only over values the
        // grouping sets don't null out.
        facts.drop_ungrouped_clauses(&self.grouping_omitted);
        if facts.is_empty() {
            return None;
        }
        let mut narrowed = self.clone();
        narrowed.add_local_facts(facts);
        Some(narrowed)
    }

    /// Reduce the joins, then derive what CHECK constraints and
    /// disjunctions prove; a derived column forces its entry, which may
    /// reduce more joins — until nothing changes.
    fn recompute(&mut self) {
        // From scratch: what held before a join made an entry nullable
        // may not hold anymore.
        self.derived_matched = Facts::default();
        self.derived_where = Facts::default();
        self.derived_local = Facts::default();
        for _ in 0..8 {
            self.reduce_joins();
            if !self.derive() {
                return;
            }
        }
    }

    /// PG's `reduce_outer_joins`, outermost join first: an outer join
    /// whose nullable side holds an entry proven not null-extended is an
    /// inner join (a FULL one loses that side's null-extension), and the
    /// ON clause of a join that is now inner proves its facts about both
    /// sides — passed down to the joins below, as PG passes
    /// `nonnullable_rels`. A LEFT join's ON proves its facts about its
    /// nullable side only (the preserved side's rows stay when it fails),
    /// a FULL join's about neither. A join following a foreign key never
    /// null-extends its parent side.
    fn reduce_joins(&mut self) {
        let mut forced = self.forced_rels.clone();
        forced.extend(self.derived_where.rels.iter().cloned());
        forced.extend(self.derived_local.rels.iter().cloned());
        let mut join_nullable = HashSet::new();
        let mut matched = Facts::default();
        let mut kinds = vec![JoinKind::Inner; self.joins.len()];
        let mut extended_above = vec![false; self.joins.len()];
        for (idx, j) in self.joins.iter().enumerate().rev() {
            // The joins above were seen first: whatever they null-extend.
            extended_above[idx] = j
                .left
                .iter()
                .chain(&j.right)
                .any(|a| join_nullable.contains(a));
            let mut kind = j.kind;
            // A side always matching is never null-extended.
            if j.always_matches.1 {
                kind = match kind {
                    JoinKind::Left => JoinKind::Inner,
                    JoinKind::Full => JoinKind::Right,
                    k => k,
                };
            }
            if j.always_matches.0 {
                kind = match kind {
                    JoinKind::Right => JoinKind::Inner,
                    JoinKind::Full => JoinKind::Left,
                    k => k,
                };
            }
            if let Some(fk) = &j.fk
                && self.fk_child_present(fk, &forced)
            {
                kind = match (kind, fk.parent_is_left) {
                    (JoinKind::Left, false) | (JoinKind::Right, true) => JoinKind::Inner,
                    // The parent side of a FULL join is never
                    // null-extended: what's left is the child's.
                    (JoinKind::Full, false) => JoinKind::Right,
                    (JoinKind::Full, true) => JoinKind::Left,
                    (k, _) => k,
                };
            }
            let l = j.left.iter().any(|a| forced.contains(a));
            let r = j.right.iter().any(|a| forced.contains(a));
            let kind = match (kind, l, r) {
                (JoinKind::Left, _, true) | (JoinKind::Right, true, _) => JoinKind::Inner,
                (JoinKind::Full, true, true) => JoinKind::Inner,
                (JoinKind::Full, true, false) => JoinKind::Left,
                (JoinKind::Full, false, true) => JoinKind::Right,
                (k, _, _) => k,
            };
            kinds[idx] = kind;
            let proven: Option<&HashSet<String>> = match kind {
                JoinKind::Inner => None,
                JoinKind::Left => {
                    join_nullable.extend(j.right.iter().cloned());
                    Some(&j.right)
                }
                JoinKind::Right => {
                    join_nullable.extend(j.left.iter().cloned());
                    Some(&j.left)
                }
                JoinKind::Full => {
                    join_nullable.extend(j.left.iter().chain(&j.right).cloned());
                    continue;
                }
            };
            let side: HashSet<String> = match proven {
                Some(side) => side.clone(),
                None => j.left.union(&j.right).cloned().collect(),
            };
            let side = side_with_inner(&side, &self.aliased);
            let all_on = self.translated(j.on.clone());
            let mut on = all_on.clone().restricted_to(&side);
            // `a LEFT JOIN b ON a.x = b.y`: a row of `b` is there only with
            // `b.y = a.x`, so `b.y` holds what `a.x` does — never the other
            // way round (the preserved row stays when the ON fails).
            for e in &all_on.same {
                if side.contains(&e.0.0) && !on.same.contains(e) {
                    on.same.push(e.clone());
                }
            }
            forced.extend(on.rels.iter().cloned());
            matched = matched.union(on);
        }
        self.final_kinds = kinds;
        self.extended_above = extended_above;
        self.join_nullable = join_nullable;
        self.matched_facts = matched;
    }

    /// Whether a foreign-key join's child rows are there with non-NULL
    /// keys in every row the query yields: so where the join was formed,
    /// or by what WHERE (or a value's own context) proves of the keys —
    /// or of the child, forced (by a qual or a join above, never this
    /// join's own ON) not null-extended, with NOT NULL keys.
    fn fk_child_present(&self, fk: &FkMatch, forced: &HashSet<String>) -> bool {
        fk.child_present
            || fk.child_cols.iter().all(|(c, base)| {
                self.where_facts.columns.contains(c)
                    || self.local_facts.columns.contains(c)
                    || self.derived_where.columns.contains(c)
                    || self.derived_local.columns.contains(c)
                    || (*base && forced.contains(&c.0))
            })
    }

    /// The clauses of the facts that hold at `level` about FROM entry
    /// `alias` (see [`crate::nonnull::Facts::clauses`]): what its ON says —
    /// TRUE whenever its row is there — what the WHERE proves of every row,
    /// and, where a value is read, what the level's own quals (a HAVING, a
    /// CASE branch's WHENs, a FILTER) prove of it.
    fn entry_clauses(&self, alias: &str, level: Level) -> Vec<Clause> {
        let mut sources: Vec<&Facts> = vec![&self.matched_facts];
        sources.extend(
            self.entry_facts
                .iter()
                .filter(|(a, _)| a == alias)
                .map(|(_, f)| f),
        );
        if level != Level::Matched {
            sources.push(&self.where_facts);
        }
        if level == Level::Local {
            sources.push(&self.local_facts);
        }
        let mut out: Vec<Clause> = Vec::new();
        for f in sources {
            for (a, c) in &f.clauses {
                if a == alias && !out.contains(c) {
                    out.push(c.clone());
                }
            }
        }
        out
    }

    /// What the CHECK constraints of `entry` prove where a value is read,
    /// read together with the clauses the level's quals prove of its row.
    fn entry_checks<'a>(&'a self, entry: &'a EntryChecks) -> std::borrow::Cow<'a, RelationChecks> {
        entry
            .checks
            .with_clauses(self.entry_clauses(&entry.alias, Level::Local))
    }

    /// What the joint clauses of the WHERE (see
    /// [`crate::nonnull::Facts::joint_clauses`]) prove of the entries they
    /// link, at `level`: each connected group of entries is solved as one
    /// clause set — its members' CHECK constraints renamed to
    /// `alias\u{4}column` ([`crate::nonnull::joint_name`]) and the group's
    /// clauses added — so a constraint of one entry refutes an alternative
    /// of another's. An entry on the nullable side of an outer join brings
    /// no constraints, as in the per-entry solve (a NULL-extended row
    /// breaks none); its columns are still known to the clauses, as they may
    /// be there. So does an entry with no [`EntryChecks`]. Only column facts
    /// come out ([`ClauseSet::derive_qualified`]).
    fn derive_joint(&self, level: Level) -> Facts {
        let joints = &self.where_facts.joint_clauses;
        if joints.is_empty() || !matches!(level, Level::Where | Level::Local) {
            return Facts::default();
        }
        let mut found = Facts::default();
        for (aliases, clauses) in joint_groups(joints) {
            // Past the reading's size, the per-entry facts stand alone.
            if aliases.len() > MAX_JOINT_ALIASES {
                continue;
            }
            let entries: Vec<&EntryChecks> = aliases
                .iter()
                .filter_map(|alias| self.checks.iter().find(|e| &e.alias == alias))
                .filter(|entry| !self.alias_is_nullable(&entry.alias))
                .collect();
            let total = clauses.len()
                + entries
                    .iter()
                    .map(|entry| entry.checks.clause_count())
                    .sum::<usize>();
            if total > MAX_JOINT_CLAUSES {
                continue;
            }
            let mut set: Option<RelationChecks> = None;
            for entry in &entries {
                let renamed = entry
                    .checks
                    .with_clauses(self.entry_clauses(&entry.alias, level))
                    .into_owned()
                    .renamed(|c| Some(crate::nonnull::joint_name(&entry.alias, c)))
                    // Its atoms are about its own row: not another entry's
                    // of the same text.
                    .with_row_atoms(&entry.alias);
                set = Some(match set {
                    None => renamed,
                    Some(previous) => previous.merge(renamed),
                });
            }
            let Some(set) = set else {
                continue;
            };
            // Normalized against the merged spaces and split into the column
            // ones and those about an expression subject, as the entry's own
            // constraints are (see [`ClauseSet::with_clauses`]).
            let set = set.with_clauses(clauses).into_owned();
            let level_of = |name: &str| -> Option<Level> {
                let (alias, column) = crate::nonnull::joint_split(name)?;
                let key = (alias.to_owned(), column.to_owned());
                let row_value = level != Level::Local
                    || !self.grouping_omitted.contains(&key)
                    || self.local_facts.columns.contains(&key)
                    || self.derived_local.columns.contains(&key);
                Some(if row_value { level } else { Level::Where })
            };
            let non_null = |name: &str| -> bool {
                let Some((alias, column)) = crate::nonnull::joint_split(name) else {
                    return false;
                };
                let Some(at) = level_of(name) else {
                    return false;
                };
                let base = self
                    .checks
                    .iter()
                    .find(|e| e.alias == alias)
                    .is_some_and(|e| e.base_not_null.get(column) == Some(&true));
                !self.nullable_at(at, alias, column, base)
            };
            let null = |name: &str| -> bool {
                let Some((alias, column)) = crate::nonnull::joint_split(name) else {
                    return false;
                };
                level_of(name)
                    .is_some_and(|at| self.null_at(at, &(alias.to_owned(), column.to_owned())))
            };
            let equals = |name: &str| -> Option<Literal> {
                let (alias, column) = crate::nonnull::joint_split(name)?;
                self.equals_at(level_of(name)?, &(alias.to_owned(), column.to_owned()))
            };
            let preds = |name: &str| -> Vec<ValPred> {
                let Some((alias, column)) = crate::nonnull::joint_split(name) else {
                    return Vec::new();
                };
                level_of(name).map_or_else(Vec::new, |at| {
                    self.preds_at(at, &(alias.to_owned(), column.to_owned()))
                })
            };
            found = found.union(set.derive_qualified(&Knowledge {
                non_null: &non_null,
                null: &null,
                equals: &equals,
                preds: &preds,
            }));
        }
        found
    }

    /// What the CHECK constraints and the disjunctions prove at each
    /// level, given everything else. Returns whether anything new was
    /// found.
    fn derive(&mut self) -> bool {
        let before = (
            self.derived_matched.clone(),
            self.derived_where.clone(),
            self.derived_local.clone(),
        );
        for level in [Level::Matched, Level::Where, Level::Local] {
            let mut found = Facts::default();
            for entry in &self.checks {
                // Past the row-is-there level, a NULL-extended row breaks
                // no constraint: only an entry that is always there counts.
                if level != Level::Matched && self.alias_is_nullable(&entry.alias) {
                    continue;
                }
                // A constraint speaks of a row's values. Read after
                // grouping, a column some grouping set nulls out is the
                // row's value only where it reads non-NULL: otherwise what
                // holds of it as read (NULL, or a value when not NULL)
                // says nothing of the row, and only what held of the rows
                // before grouping does.
                let level_of = |c: &str| {
                    let key = (entry.alias.clone(), c.to_owned());
                    let row_value = level != Level::Local
                        || !self.grouping_omitted.contains(&key)
                        || self.local_facts.columns.contains(&key)
                        || self.derived_local.columns.contains(&key);
                    if row_value { level } else { Level::Where }
                };
                let non_null = |c: &str| {
                    !self.nullable_at(
                        level_of(c),
                        &entry.alias,
                        c,
                        entry.base_not_null.get(c) == Some(&true),
                    )
                };
                let null =
                    |c: &str| self.null_at(level_of(c), &(entry.alias.clone(), c.to_owned()));
                let equals =
                    |c: &str| self.equals_at(level_of(c), &(entry.alias.clone(), c.to_owned()));
                let preds =
                    |c: &str| self.preds_at(level_of(c), &(entry.alias.clone(), c.to_owned()));
                let k = Knowledge {
                    non_null: &non_null,
                    null: &null,
                    equals: &equals,
                    preds: &preds,
                };
                // What a qual TRUE there proves of its row is knowledge of
                // the constraints too (an ON's alternatives get refuted).
                let checks = entry
                    .checks
                    .with_clauses(self.entry_clauses(&entry.alias, level));
                found = found.union(checks.derive(&entry.alias, &k));
            }
            // The WHERE's clauses over several entries, solved together
            // with their constraints.
            found = found.union(self.derive_joint(level));
            // An entry always there brings what holds wherever its row is.
            if level == Level::Where {
                for (alias, f) in &self.entry_facts {
                    if !self.alias_is_nullable(alias) {
                        found = found.union(self.translated(f.clone()));
                    }
                }
            }
            // A disjunction with all but one of its columns NULL proves
            // that one.
            for d in self.disjunctions_at(level) {
                let left: BTreeSet<Col> = d
                    .iter()
                    .filter(|c| !self.null_at(level, c))
                    .cloned()
                    .collect();
                if left.len() == 1 {
                    let (a, c) = left.into_iter().next().expect("one column");
                    found = found.union(Facts::column(&a, &c));
                }
            }
            // Under grouping sets, a value read after grouping may be one
            // a grouping set nulled out: nothing is derived for those.
            if level == Level::Local {
                found.columns.retain(|c| !self.grouping_omitted.contains(c));
                found
                    .disjunctions
                    .retain(|d| d.iter().all(|c| !self.grouping_omitted.contains(c)));
            }
            let target = match level {
                Level::Matched => &mut self.derived_matched,
                Level::Where => &mut self.derived_where,
                Level::Local => &mut self.derived_local,
            };
            if level == Level::Matched {
                // A row-is-there fact forces nothing; nor is an
                // expression of a NULL-extended row non-NULL. (The clauses
                // here are about the row's own columns, which a
                // NULL-extended one doesn't have.)
                found.rels.clear();
                found.exprs.clear();
                found.expr_preds.clear();
                found.clauses.clear();
                found.joint_clauses.clear();
            }
            *target = std::mem::take(target).union(found);
        }
        before
            != (
                self.derived_matched.clone(),
                self.derived_where.clone(),
                self.derived_local.clone(),
            )
    }

    /// Whether column `(alias, column)` may be NULL at `level`.
    fn nullable_at(&self, level: Level, alias: &str, column: &str, base_not_null: bool) -> bool {
        let key = (alias.to_owned(), column.to_owned());
        if level == Level::Local
            && (self.local_facts.columns.contains(&key)
                || self.derived_local.columns.contains(&key))
        {
            return false;
        }
        if level != Level::Matched
            && (self.where_facts.columns.contains(&key)
                || self.derived_where.columns.contains(&key))
        {
            return false;
        }
        !(base_not_null
            || self.matched_facts.columns.contains(&key)
            || self.derived_matched.columns.contains(&key))
    }

    fn null_at(&self, level: Level, c: &Col) -> bool {
        self.matched_facts.nulls.contains(c)
            || self.derived_matched.nulls.contains(c)
            || (level != Level::Matched
                && (self.where_facts.nulls.contains(c) || self.derived_where.nulls.contains(c)))
            || (level == Level::Local
                && (self.local_facts.nulls.contains(c) || self.derived_local.nulls.contains(c)))
    }

    fn equals_at(&self, level: Level, c: &Col) -> Option<Literal> {
        let mut sources = vec![&self.matched_facts];
        if level != Level::Matched {
            sources.push(&self.where_facts);
        }
        if level == Level::Local {
            sources.push(&self.local_facts);
        }
        sources.into_iter().find_map(|f| f.equals.get(c).cloned())
    }

    /// The facts that hold at `level`.
    fn facts_at(&self, level: Level) -> Vec<&Facts> {
        let mut sources = vec![&self.matched_facts];
        if level != Level::Matched {
            sources.push(&self.where_facts);
        }
        if level == Level::Local {
            sources.push(&self.local_facts);
        }
        sources
    }

    /// Column `c` and every column whose value it is wherever it is
    /// non-NULL at `level`: the columns an equality with another column
    /// ties it to ([`Facts::same`]), transitively, and an aliased join's
    /// column and the one inside it. Under grouping sets, only `c`: a
    /// column read after grouping may be NULL where the row's isn't.
    fn class_at(&self, level: Level, c: &Col) -> Vec<Col> {
        let mut class = vec![c.clone()];
        if !self.grouping_omitted.is_empty() {
            return class;
        }
        let facts = self.facts_at(level);
        let edges: Vec<(&Col, &Col)> = facts
            .iter()
            .flat_map(|f| f.same.iter().map(|(t, s)| (t, s)))
            .chain(
                self.aliased
                    .iter()
                    .flat_map(|(outer, (inner, _))| [(outer, inner), (inner, outer)]),
            )
            .collect();
        if edges.is_empty() {
            return class;
        }
        let mut i = 0;
        while let Some(x) = class.get(i).cloned() {
            for (t, s) in &edges {
                if **t == x && !class.contains(s) {
                    class.push((*s).clone());
                }
            }
            i += 1;
        }
        class
    }

    /// What holds of column `c`'s value at `level`, if it is non-NULL —
    /// and of the value of every column of its class ([`Self::class_at`]).
    fn preds_at(&self, level: Level, c: &Col) -> Vec<ValPred> {
        let facts = self.facts_at(level);
        let mut out: Vec<ValPred> = Vec::new();
        for m in self.class_at(level, c) {
            for f in &facts {
                for (pc, p) in &f.preds {
                    if *pc == m && !out.contains(p) {
                        out.push(p.clone());
                    }
                }
            }
            if let Some(v) = self.equals_at(level, &m) {
                let p = ValPred::In(vec![v]);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }

    /// The knowledge the CHECK constraints of `entry` are read with where
    /// a value is read: a column non-NULL as read (outer joins and
    /// grouping sets included), with what holds there.
    fn with_local_knowledge<R>(
        &self,
        entry: &EntryChecks,
        f: impl FnOnce(&Knowledge<'_>) -> R,
    ) -> R {
        let col = |c: &str| (entry.alias.clone(), c.to_owned());
        let non_null =
            |c: &str| !self.is_nullable(&entry.alias, c, entry.base_not_null.get(c) == Some(&true));
        let null = |c: &str| self.null_at(Level::Local, &col(c));
        let equals = |c: &str| self.equals_at(Level::Local, &col(c));
        let preds = |c: &str| self.preds_at(Level::Local, &col(c));
        f(&Knowledge {
            non_null: &non_null,
            null: &null,
            equals: &equals,
            preds: &preds,
        })
    }

    /// What holds of column `c`'s value, non-NULL, where it is read: the
    /// conditions on it (`WHERE kind IN ('a', 'b')`, a CASE branch's WHEN,
    /// an ON) and its table's CHECK constraints — from which a [`Space`]
    /// tells the values or bounds it is left.
    ///
    /// A column another one is equal to ([`Self::class_at`]) holds what
    /// that one's conditions and CHECK constraints say too.
    pub fn column_preds(&self, c: &Col) -> Vec<ValPred> {
        if crate::nonnull::disabled() {
            return Vec::new();
        }
        let mut preds = self.preds_at(Level::Local, c);
        for m in self.class_at(Level::Local, c) {
            // What the WHERE's clauses over several entries proved of it,
            // solved with their constraints (`derive_joint`): an entry
            // with no constraints of its own gets its values only there.
            // Each holds of the value if non-NULL, so one a grouping set
            // nulled out as read is no exception.
            for (pc, p) in &self.derived_local.preds {
                if *pc == m && !preds.contains(p) {
                    preds.push(p.clone());
                }
            }
            if let Some(entry) = self.checks.iter().find(|e| e.alias == m.0)
                && !entry.checks.contradict_alone(&entry.base_not_null)
                && let Some(more) = self
                    .with_local_knowledge(entry, |k| self.entry_checks(entry).column_preds(&m.1, k))
            {
                for p in more {
                    if !preds.contains(&p) {
                        preds.push(p);
                    }
                }
            }
        }
        preds
    }

    /// Whether column `c` (of type `type_oid` under `collation`, refined
    /// as `refine`), where it is non-NULL as read, holds one value in every
    /// row: equal to a query parameter ([`Facts::params`]), or left one
    /// value — or none — by its refinement (a subquery's column its `WHERE`
    /// fixes), conditions and CHECK constraints ([`Self::column_preds`]:
    /// `kind = 'a'`, `kind IN ('a')`, `n BETWEEN 4 AND 4`, `CHECK (kind =
    /// 'a')`).
    /// Through a column it is equal to ([`Self::class_at`]) too. One value
    /// as the type's equality compares it: `numeric` `1.0` and `1.00` are
    /// one.
    pub(crate) fn single_value(
        &self,
        c: &Col,
        type_oid: crate::oid::PgTypeOid,
        collation: Option<crate::oid::PgCollationOid>,
        refine: &crate::refine::Refinement,
        snapshot: &crate::pg_catalog::PgCatalog,
    ) -> bool {
        if crate::nonnull::disabled() {
            return false;
        }
        let facts = self.facts_at(Level::Local);
        if self
            .class_at(Level::Local, c)
            .iter()
            .any(|m| facts.iter().any(|f| f.params.contains_key(m)))
        {
            return true;
        }
        crate::nonnull::checks::Space::of(type_oid, collation, snapshot)
            .with_refinement(refine)
            .single_value(&self.column_preds(c))
    }

    /// Whether no row can be what holds where a value is read: a CASE's
    /// ELSE after WHENs that cover every case (`CASE WHEN a IS NULL … WHEN
    /// a IS NOT NULL …`, every label of an enum, every value a CHECK
    /// allows). `column` gives a column's own NOT NULL and how its values
    /// compare (`None` for one it can't tell).
    pub fn unreachable(&self, column: &dyn Fn(&Col) -> Option<(bool, Space)>) -> bool {
        // The row an aggregate makes from no input is there however
        // impossible a row of the input is.
        if crate::nonnull::disabled() || self.where_exprs_off {
            return false;
        }
        let levels = [&self.matched_facts, &self.where_facts, &self.local_facts];
        let mut cols: Vec<Col> = levels
            .iter()
            .flat_map(|f| {
                f.preds
                    .iter()
                    .map(|(c, _)| c.clone())
                    .chain(f.equals.keys().cloned())
                    .chain(f.nulls.iter().cloned())
            })
            .chain(self.derived_matched.nulls.iter().cloned())
            .chain(self.derived_where.nulls.iter().cloned())
            .chain(self.derived_local.nulls.iter().cloned())
            .collect();
        cols.sort();
        cols.dedup();
        for c in &cols {
            let Some((base, space)) = column(c) else {
                continue;
            };
            if self.is_nullable(&c.0, &c.1, base) {
                continue;
            }
            if self.null_at(Level::Local, c) || space.contradictory(&self.preds_at(Level::Local, c))
            {
                return true;
            }
        }
        // A row of a relation no row of which is that. Not under grouping
        // sets, which null out some of a row's values and keep others.
        if !self.grouping_omitted.is_empty() {
            return false;
        }
        // Constraints no row can satisfy on their own are misread (or the
        // table is empty): no proof that a row isn't there.
        self.checks.iter().any(|entry| {
            if self.alias_is_nullable(&entry.alias)
                || entry.checks.contradict_alone(&entry.base_not_null)
            {
                return false;
            }
            self.with_local_knowledge(entry, |k| self.entry_checks(entry).contradicts(k))
        })
    }

    /// The disjunctions known at `level`: a row-is-there one only while
    /// its entries are always there; before grouping ones not over a
    /// column a grouping set may null out, when read after it.
    fn disjunctions_at(&self, level: Level) -> Vec<BTreeSet<Col>> {
        let mut out: Vec<BTreeSet<Col>> = Vec::new();
        let matched = self
            .matched_facts
            .disjunctions
            .iter()
            .chain(&self.derived_matched.disjunctions);
        for d in matched {
            if level == Level::Matched || d.iter().all(|(a, _)| !self.alias_is_nullable(a)) {
                out.push(d.clone());
            }
        }
        if level != Level::Matched {
            out.extend(
                self.where_facts
                    .disjunctions
                    .iter()
                    .chain(&self.derived_where.disjunctions)
                    .cloned(),
            );
        }
        if level == Level::Local {
            out.retain(|d| d.iter().all(|c| !self.grouping_omitted.contains(c)));
            out.extend(
                self.local_facts
                    .disjunctions
                    .iter()
                    .chain(&self.derived_local.disjunctions)
                    .cloned(),
            );
        }
        out
    }

    /// Whether some grouping set leaves out a grouped expression (not a
    /// plain column): see [`crate::grouping::expr_key`].
    pub fn grouping_omits_exprs(&self) -> bool {
        !self.grouping_omitted.is_empty()
            && self
                .grouping_omitted
                .iter()
                .any(|(a, _)| a == crate::grouping::EXPR_KEY)
    }

    /// Set the columns some grouping set leaves out — with, for each, the
    /// columns that are the same value: a `JOIN USING` merged column and
    /// its constituents, an aliased join's column and the one inside.
    pub fn set_grouping_omitted(&mut self, omitted: HashSet<Col>) {
        let mut all = omitted.clone();
        for c in &omitted {
            if let Some(m) = self.merged.get(c) {
                all.insert(m.left.0.clone());
                all.insert(m.right.0.clone());
            }
            if let Some((inner, _)) = self.aliased.get(c) {
                all.insert(inner.clone());
            }
        }
        for (col, m) in &self.merged {
            if omitted.contains(&m.left.0) || omitted.contains(&m.right.0) {
                all.insert(col.clone());
            }
        }
        for (col, (inner, _)) in &self.aliased {
            if omitted.contains(inner) {
                all.insert(col.clone());
            }
        }
        self.level_grouping_omitted = all.clone();
        self.grouping_omitted = all;
        // What was derived for the level before (from the CHECK
        // constraints of the entries FROM registered) assumed every value
        // read is its row's: derive again under the grouping sets.
        self.recompute();
    }

    /// Whether a qual proved the expression keyed `key` (see
    /// [`crate::nonnull::exprs`]) non-NULL where it is read: where a HAVING,
    /// WHEN or FILTER did, or WHERE — unless grouping sets may null out
    /// what it is computed from after WHERE.
    pub fn expr_proven_non_null(&self, key: &str) -> bool {
        self.local_facts.exprs.contains(key)
            || (self.grouping_omitted.is_empty()
                && !self.where_exprs_off
                && (self.where_facts.exprs.contains(key)
                    || self.derived_where.exprs.contains(key)
                    || self.derived_local.exprs.contains(key)))
    }

    /// Whether any expression fact holds here (a cheap pre-check).
    pub fn has_expr_facts(&self) -> bool {
        !self.local_facts.exprs.is_empty()
            || !self.where_facts.exprs.is_empty()
            || !self.derived_where.exprs.is_empty()
            || !self.derived_local.exprs.is_empty()
            || !self.local_facts.expr_preds.is_empty()
            || !self.where_facts.expr_preds.is_empty()
            || !self.derived_where.expr_preds.is_empty()
            || !self.derived_local.expr_preds.is_empty()
    }

    /// What the CHECK constraints and the conditions holding here say of the
    /// expression keyed `key`, whose calls resolved to `procs`, if it is
    /// non-NULL: its value predicates — from the levels
    /// [`Self::expr_proven_non_null`] reads.
    pub fn expr_preds(&self, key: &str, procs: &[crate::oid::PgProcOid]) -> Vec<ValPred> {
        let mut out = Vec::new();
        let mut add = |facts: &Facts| {
            for (k, ps, p) in &facts.expr_preds {
                if k == key && ps == procs && !out.contains(p) {
                    out.push(p.clone());
                }
            }
        };
        add(&self.local_facts);
        if self.grouping_omitted.is_empty() && !self.where_exprs_off {
            add(&self.where_facts);
            add(&self.derived_where);
            add(&self.derived_local);
        }
        out
    }

    /// Whether at least one of `cols` is known non-NULL where the value is
    /// read: what COALESCE / GREATEST / LEAST over them needs to be.
    pub fn some_non_null(&self, cols: &[Col]) -> bool {
        let set: HashSet<&Col> = cols.iter().collect();
        if self
            .disjunctions_at(Level::Local)
            .iter()
            .any(|d| d.iter().all(|c| set.contains(c)))
        {
            return true;
        }
        // A FULL join's row has one side or the other (unless a join above
        // null-extends both): a column of each side non-NULL whenever its
        // side is there makes one of them non-NULL.
        let usable = |c: &Col| set.contains(c) && !self.grouping_omitted.contains(c);
        let full = self.joins.iter().enumerate().any(|(idx, j)| {
            j.full_sides.as_ref().is_some_and(|[l, r]| {
                self.final_kinds.get(idx) == Some(&JoinKind::Full)
                    && self.extended_above.get(idx) == Some(&false)
                    && l.iter().any(usable)
                    && r.iter().any(usable)
            })
        });
        if full {
            return true;
        }
        // The CHECK constraints of their entry, case by case.
        let Some(alias) = cols.first().map(|c| c.0.clone()) else {
            return false;
        };
        if cols.iter().any(|c| c.0 != alias) || !self.grouping_omitted.is_empty() {
            return false;
        }
        let names: Vec<String> = cols.iter().map(|c| c.1.clone()).collect();
        self.checks.iter().any(|entry| {
            if entry.alias != alias
                || self.alias_is_nullable(&entry.alias)
                || entry.checks.contradict_alone(&entry.base_not_null)
            {
                return false;
            }
            self.with_local_knowledge(entry, |k| self.entry_checks(entry).some_non_null(k, &names))
        })
    }

    /// `sources` (FROM entries of this level, handed down to a nested
    /// query as outer or LATERAL references) with this level's
    /// nullability baked into their columns: the nested query has its own
    /// context, which knows nothing of this level's joins and quals.
    pub fn bake_sources(
        &self,
        sources: &[crate::scope::TableSource],
    ) -> Vec<crate::scope::TableSource> {
        sources
            .iter()
            .map(|s| {
                let mut s = s.clone();
                for c in s.columns.iter_mut().chain(s.system_columns.iter_mut()) {
                    c.base_not_null = !self.is_nullable(&c.table_alias, &c.name, c.base_not_null);
                }
                s.null_row |= self.alias_is_nullable(&s.alias);
                s
            })
            .collect()
    }

    /// The frame options a window call's `OVER` clause runs over: its own,
    /// or — for `OVER w` — those of the named window (`None` when unknown).
    pub fn window_frame_options(&self, over: &typedpg_pg_query::ast::WindowDef) -> Option<i32> {
        if over.name.is_empty() {
            Some(over.frame_options)
        } else {
            self.window_frames.get(&over.name).copied()
        }
    }

    /// What `flatten_join_alias_vars` replaces column `col` of an aliased
    /// join, or a `JOIN USING` merged column, by: the column of the entry
    /// inside it — a merged column's left constituent in an inner or LEFT
    /// join, its right one in a RIGHT join. `None` for a FULL join's (a
    /// COALESCE of both, each null-extended) or any other column.
    /// Returns that column and its own NOT NULL.
    pub fn join_alias_target(&self, col: &Col) -> Option<(Col, bool)> {
        if let Some(m) = self.merged.get(col) {
            return match self.joins.get(m.join)?.kind {
                JoinKind::Inner | JoinKind::Left => Some(m.left.clone()),
                JoinKind::Right => Some(m.right.clone()),
                JoinKind::Full => None,
            };
        }
        self.aliased.get(col).cloned()
    }

    /// Whether a Var of `table_alias` read here has `varnullingrels`: the
    /// entry is on the nullable side of an outer join of this level already
    /// recorded, before any reduction (`reduce_outer_joins` runs after the
    /// planner folds the expressions) — or marked nullable outright.
    pub fn syntactically_nulled(&self, table_alias: &str) -> bool {
        self.nullable_aliases.contains(table_alias)
            || self.joins.iter().any(|j| match j.kind {
                JoinKind::Inner => false,
                JoinKind::Left => j.right.contains(table_alias),
                JoinKind::Right => j.left.contains(table_alias),
                JoinKind::Full => j.left.contains(table_alias) || j.right.contains(table_alias),
            })
    }

    /// Whether the source `table_alias` is on the nullable side of an outer
    /// join — a whole-row reference to it (`SELECT u FROM a LEFT JOIN u …`)
    /// is then NULL for the null-extended rows.
    pub fn alias_is_nullable(&self, table_alias: &str) -> bool {
        self.nullable_aliases.contains(table_alias) || self.join_nullable.contains(table_alias)
    }

    /// Check if a column is nullable, considering, in order: a qual proving
    /// it non-NULL where it is read (HAVING, WHEN, FILTER); a grouping set
    /// in `GROUPING SETS`/`ROLLUP`/`CUBE` omitting it; the WHERE clause
    /// proving it non-NULL; its source being on the nullable side of an
    /// outer join; for a `JOIN USING` merged column or an aliased join's,
    /// the columns it is made of; an ON clause or a CHECK constraint
    /// proving it non-NULL whenever its row is there; and the column's own
    /// definition.
    pub fn is_nullable(&self, table_alias: &str, column_name: &str, base_not_null: bool) -> bool {
        self.is_nullable_at_depth(table_alias, column_name, base_not_null, 0)
    }

    /// [`Self::is_nullable`], following merged and aliased-join columns at
    /// most a few levels deep: a reused name (`(t JOIN u USING (id)) AS t`)
    /// can make them point back at themselves, and then nothing is assumed.
    fn is_nullable_at_depth(
        &self,
        table_alias: &str,
        column_name: &str,
        base_not_null: bool,
        depth: u32,
    ) -> bool {
        if depth > 16 {
            return true;
        }
        let key = (table_alias.to_owned(), column_name.to_owned());
        let holds = |f: &Facts| !f.columns.is_empty() && f.columns.contains(&key);
        if holds(&self.local_facts) || holds(&self.derived_local) {
            return false;
        }
        if !self.grouping_omitted.is_empty() && self.grouping_omitted.contains(&key) {
            // Some grouping set excludes this column → PG produces NULL there.
            return true;
        }
        if holds(&self.where_facts) || holds(&self.derived_where) {
            return false;
        }
        if self.alias_is_nullable(table_alias) {
            // Table is on nullable side of JOIN → column is always nullable.
            return true;
        }
        if holds(&self.matched_facts) || holds(&self.derived_matched) {
            return false;
        }
        if let Some(m) = self.merged.get(&key) {
            let side =
                |(c, base): &(Col, bool)| self.is_nullable_at_depth(&c.0, &c.1, *base, depth + 1);
            let written = self.joins.get(m.join).map_or(JoinKind::Full, |j| j.kind);
            let now = self
                .final_kinds
                .get(m.join)
                .copied()
                .unwrap_or(JoinKind::Full);
            // buildMergedJoinVar: the left value for an inner or LEFT join
            // (an inner pair is equal, and both non-NULL under a strict
            // `=`), the right one for a RIGHT join, COALESCE of both for a
            // FULL one — NULL only when the side(s) its rows have are.
            return match (written, now) {
                (_, JoinKind::Inner) if m.eq_strict => false,
                (JoinKind::Inner | JoinKind::Left, _) => side(&m.left),
                (JoinKind::Right, _) => side(&m.right),
                (JoinKind::Full, JoinKind::Inner) => side(&m.left) && side(&m.right),
                (JoinKind::Full, JoinKind::Left) => side(&m.left),
                (JoinKind::Full, JoinKind::Right) => side(&m.right),
                (JoinKind::Full, JoinKind::Full) => !(m.inside_not_null.0 && m.inside_not_null.1),
            };
        }
        if let Some((inner, base)) = self.aliased.get(&key) {
            return self.is_nullable_at_depth(&inner.0, &inner.1, *base, depth + 1);
        }
        // Column nullability comes from table definition.
        !base_not_null
    }
}

/// `side` plus the entries inside its aliased joins.
fn side_with_inner(side: &HashSet<String>, aliased: &HashMap<Col, (Col, bool)>) -> HashSet<String> {
    let mut out = side.clone();
    for ((j, _), ((inner, _), _)) in aliased {
        if side.contains(j) {
            out.insert(inner.clone());
        }
    }
    out
}

/// The most entries one group of joint clauses is solved over. A group is a
/// connected set of joined entries: beyond a handful the merged constraint
/// set only grows, and the solver is quadratic in its clauses.
const MAX_JOINT_ALIASES: usize = 8;

/// The most clauses — the entries' own and the joint ones — one group's
/// solver reads. At 256 the fixpoint's passes stay cheap (a few tens of
/// thousands of literal checks), while a group of 8 entries would need 32
/// clauses each to reach it.
const MAX_JOINT_CLAUSES: usize = 256;

/// The joint clauses grouped by the entries they link: one group per
/// connected set of aliases, with the clauses naming any of them. A clause
/// that names no column (only atoms) links nothing and is left out.
fn joint_groups(joints: &[Clause]) -> Vec<(Vec<String>, Vec<Clause>)> {
    let mut groups: Vec<(BTreeSet<String>, Vec<Clause>)> = Vec::new();
    for clause in joints {
        let mut aliases = crate::nonnull::joint_aliases(clause);
        if aliases.is_empty() {
            continue;
        }
        let mut clauses = vec![clause.clone()];
        let mut i = 0;
        while i < groups.len() {
            if groups[i].0.intersection(&aliases).next().is_some() {
                let (set, joined) = groups.remove(i);
                aliases.extend(set);
                for c in joined {
                    if !clauses.contains(&c) {
                        clauses.push(c);
                    }
                }
            } else {
                i += 1;
            }
        }
        groups.push((aliases, clauses));
    }
    groups
        .into_iter()
        .map(|(aliases, clauses)| (aliases.into_iter().collect(), clauses))
        .collect()
}

/// Collect all table aliases from a scope source list.
pub(crate) fn collect_aliases(sources: &[crate::scope::TableSource]) -> Vec<String> {
    sources.iter().map(|s| s.alias.clone()).collect()
}
