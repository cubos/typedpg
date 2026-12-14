//! Query cardinality proofs for the lint rules that need them: whether a
//! `SELECT` (or a whole statement) provably yields at most one row, and
//! which plain `DISTINCT` keywords are redundant.
//!
//! Unlike the simplification rules, these prove nothing is *rewritten*:
//! [`redundant_distinct_spans`] only reports the spans the `distinct`
//! simplification would delete, and [`select_at_most_one_row`] backs the
//! `redundant_limit` rule (and, later, `fetch_one` checks). A `false`
//! answer is always sound, so every case this can't prove gives up.

use typedpg_pg_query::NodeRef;
use typedpg_pg_query::ast::{
    self, AConstValue, CommonTableExpr, DeleteStmt, GroupingSetKind, InsertStmt, JoinType,
    LimitOption, MergeMatchKind, MergeStmt, Node, ReturningClause, SelectStmt, SetOperation,
    UpdateStmt, WithClause,
};

use super::Ctx;
use super::dedup::{self, CteColumn, CteEnv, CteInfo, Fields, PredicateSources, Scope};
use super::proof::{self, FromScope};
use crate::pg_catalog::{PgCatalog, ProKind, QueryView, RelKind, oid};

impl QueryView {
    /// Whether evaluating `select` — a node of this view at any nesting
    /// depth — can never raise an error: every expression of its target
    /// list, WHERE, joins, GROUP BY, HAVING, DISTINCT and ORDER BY is one
    /// [`proof::cannot_error`] accepts, and its FROM reads only stored
    /// tables. A `false` answer only withholds a rewrite, so anything the
    /// proof can't see through is `false`.
    pub fn select_is_error_free(&self, catalog: &PgCatalog, select: &SelectStmt) -> bool {
        if !self.analyzed.spreads.is_empty() {
            return false;
        }
        let ctx = Ctx {
            sql: &self.sql,
            tree: &self.tree,
            catalog,
            analyzed: &self.analyzed,
        };
        select_is_error_free_in(&ctx, select)
    }

    /// The spans of the plain `DISTINCT` keywords the `distinct` proof
    /// finds redundant, each with whether removing it can't change the
    /// errors the select raises (the lint fix's condition; a finding is
    /// still reported when it is `false`, the simplification then keeping
    /// the query as written).
    pub fn redundant_distinct_spans_with_fix(
        &self,
        catalog: &PgCatalog,
    ) -> Vec<(std::ops::Range<usize>, bool)> {
        if !self.analyzed.spreads.is_empty() {
            return Vec::new();
        }
        let ctx = Ctx {
            sql: &self.sql,
            tree: &self.tree,
            catalog,
            analyzed: &self.analyzed,
        };
        dedup::distinct_candidates_with_select(&ctx)
            .into_iter()
            .flat_map(|(select, candidate)| {
                // DISTINCT also resolves an untyped literal output to
                // `text`, which a set operation's branch otherwise leaves
                // to the set operation.
                let error_free = select_is_error_free_in(&ctx, select)
                    && !self.clauses_type_unknown_outputs(select);
                candidate
                    .edits
                    .into_iter()
                    .map(move |edit| (edit.range, error_free))
            })
            .collect()
    }
}

impl QueryView {
    /// Whether `select` — a node of this view at any nesting depth — leaves
    /// an untyped literal output (`'x'`, `NULL`) `unknown` for its context
    /// to type, so that its `DISTINCT`, `ORDER BY` or `GROUP BY` resolving
    /// it to `text` is what types it: a branch of a set operation, whose
    /// column types the set operation resolves across its branches, or the
    /// `SELECT` of an `INSERT`, whose values are coerced to the target
    /// columns (PG's `p_resolve_unknowns`). Removing such a clause there can
    /// change the type of the statement's column or value.
    pub fn clauses_type_unknown_outputs(&self, select: &SelectStmt) -> bool {
        let pointer: *const SelectStmt = select;
        let is = |node: Option<&Node>| matches!(node, Some(Node::SelectStmt(s)) if std::ptr::eq(&**s, pointer));
        let unresolved = self.tree.nodes().any(|(node, _)| match node {
            NodeRef::SelectStmt(s) if s.op != SetOperation::SetopNone => {
                s.larg.as_deref().is_some_and(|l| std::ptr::eq(l, pointer))
                    || s.rarg.as_deref().is_some_and(|r| std::ptr::eq(r, pointer))
            }
            NodeRef::InsertStmt(insert) => is(insert.select_stmt.as_ref()),
            _ => false,
        });
        unresolved
            && select.target_list.iter().any(|target| {
                matches!(
                    target,
                    Some(Node::ResTarget(rt)) if matches!(
                        rt.val.as_ref(),
                        Some(Node::AConst(c))
                            if c.isnull || matches!(c.val, Some(AConstValue::String(_)))
                    )
                )
            })
    }
}

/// The ranges in `view.sql` of the plain `DISTINCT` keywords the `distinct`
/// simplification proves redundant (exactly the spans it would delete).
///
/// Empty for a query with spreads: their sample rows are not the query.
pub fn redundant_distinct_spans(
    catalog: &PgCatalog,
    view: &QueryView,
) -> Vec<std::ops::Range<usize>> {
    if !view.analyzed.spreads.is_empty() {
        return Vec::new();
    }
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    dedup::distinct_candidates(&ctx)
        .into_iter()
        .flat_map(|candidate| candidate.edits)
        .map(|edit| edit.range)
        .collect()
}

/// Whether the `ORDER BY` keys of `select` — a node borrowed from
/// `view.tree` at any nesting depth — can tie: two rows the schema allows
/// sharing every key (see [`dedup::OrderTies`]). A `WHERE` equality to a
/// column of an enclosing query level fixes a column like a parameter does
/// (it is one value per evaluation of `select`). `Unknown` for a query
/// with spreads.
pub fn order_ties(catalog: &PgCatalog, view: &QueryView, select: &SelectStmt) -> dedup::OrderTies {
    if !view.analyzed.spreads.is_empty() {
        return dedup::OrderTies::Unknown;
    }
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    order_ties_in(&ctx, select)
}

/// [`order_ties`] of `select`, a node of `ctx`'s tree.
fn order_ties_in(ctx: &Ctx<'_>, select: &SelectStmt) -> dedup::OrderTies {
    let ties = dedup::order_ties(ctx, &dedup::cte_names(ctx.tree), select, None);
    if !matches!(ties, dedup::OrderTies::Ties(_)) {
        return ties;
    }
    // Again with the levels around `select`, which only the walk from the
    // statement's root knows.
    let mut found = None;
    let env = CteEnv::default();
    for raw in &ctx.tree.stmts {
        if let Some(root) = raw.stmt.as_ref() {
            find_select(
                ctx,
                root.to_ref(),
                None,
                &env,
                select,
                SelectCheck::OrderUnique,
                &mut found,
            );
            if found.is_some() {
                break;
            }
        }
    }
    if found == Some(true) {
        dedup::OrderTies::Unique
    } else {
        ties
    }
}

/// Whether the `DISTINCT ON` of `select` — a node borrowed from
/// `view.tree` at any nesting depth — keeps rows whose select list is the
/// same whichever of each group's rows it picks: every target-list
/// expression reads only columns of the relations the `DISTINCT ON`
/// expressions determine (the [`order_ties`] closure, with the `DISTINCT ON`
/// expressions in place of the `ORDER BY` keys), the `DISTINCT ON` columns,
/// constants, parameters or columns of an enclosing query level.
///
/// False for a query with spreads, and whenever the proof can't tell: a
/// FROM clause it can't see through (see [`order_ties`]), a `DISTINCT ON`
/// expression that isn't a plain column, or a target that reads a column of
/// an undetermined relation, a whole row, a subquery, an aggregate, a
/// window or a volatile call.
pub fn distinct_on_output_determined(
    catalog: &PgCatalog,
    view: &QueryView,
    select: &SelectStmt,
) -> bool {
    if !view.analyzed.spreads.is_empty() {
        return false;
    }
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    distinct_on_output_determined_in(&ctx, select)
}

/// [`distinct_on_output_determined`] of `select`, a node of `ctx`'s tree.
fn distinct_on_output_determined_in(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    if dedup::distinct_on_output_determined(ctx, &dedup::cte_names(ctx.tree), select, None) {
        return true;
    }
    // Again with the levels around `select`, which only the walk from the
    // statement's root knows.
    let mut found = None;
    let env = CteEnv::default();
    for raw in &ctx.tree.stmts {
        if let Some(root) = raw.stmt.as_ref() {
            find_select(
                ctx,
                root.to_ref(),
                None,
                &env,
                select,
                SelectCheck::DistinctOnOutput,
                &mut found,
            );
            if found.is_some() {
                break;
            }
        }
    }
    found == Some(true)
}

/// What each `ORDER BY` item of `select` — a node borrowed from `view.tree`
/// at any nesting depth — sorts by (see [`dedup::OrderKey`]). `None` for a
/// query with spreads, or a FROM clause the proof can't see through.
pub fn order_keys(
    catalog: &PgCatalog,
    view: &QueryView,
    select: &SelectStmt,
) -> Option<Vec<dedup::OrderKey>> {
    if !view.analyzed.spreads.is_empty() {
        return None;
    }
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    dedup::order_keys(&ctx, &dedup::cte_names(&view.tree), select)
}

/// The fewest leading `ORDER BY` items of `select` that already determine
/// a unique row, when fewer than all of them do ([`order_ties`] proves the
/// prefix unique): the items after them can't order any two rows. `None`
/// for a query with spreads.
pub fn unique_order_prefix(
    catalog: &PgCatalog,
    view: &QueryView,
    select: &SelectStmt,
) -> Option<usize> {
    if !view.analyzed.spreads.is_empty() {
        return None;
    }
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    dedup::unique_order_prefix(&ctx, &dedup::cte_names(&view.tree), select)
}

/// The positions of `select`'s `GROUP BY` items that are functionally
/// dependent on the others, or pinned to one value by `WHERE`, and that
/// PostgreSQL still accepts the query without (see
/// [`dedup::redundant_group_keys`]). Empty for a query with spreads.
pub fn redundant_group_keys(
    catalog: &PgCatalog,
    view: &QueryView,
    select: &SelectStmt,
) -> Vec<usize> {
    if !view.analyzed.spreads.is_empty() {
        return Vec::new();
    }
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    dedup::redundant_group_keys(&ctx, &dedup::cte_names(&view.tree), select)
}

/// Whether `select`, a node borrowed from `view.tree` at any nesting depth,
/// provably yields at most one row per evaluation.
///
/// Its own `LIMIT` / `OFFSET` / `FETCH` are ignored (they only remove rows;
/// `redundant_limit` needs the count before them). At most one row when:
///
/// - it is not a set operation, and no set-returning function can multiply
///   its target list, `VALUES` rows or `FROM` functions;
/// - it has no `FROM` (and a bare `VALUES` has exactly one row);
/// - it has an aggregate or `HAVING` without `GROUP BY` (one group) — at a
///   level no outer query encloses, whatever the aggregate's arguments read,
///   a `FROM` subquery included — or only `GROUP BY ()` (one empty grouping
///   set);
/// - its plain `GROUP BY` (no `GROUPING SETS` / `ROLLUP` / `CUBE`, no
///   `GROUP BY DISTINCT`) has every key one value per evaluation: a fixed
///   expression (a literal, parameter or non-volatile expression of them,
///   see [`fixed_per_evaluation`]), a plain column of a relation the key
///   proof determines that no outer join can null-extend, or a plain column
///   a level equality (`WHERE`, or the `ON` of an inner join nothing
///   null-extends) equates to such a fixed value through the column type's
///   default btree equality, under a deterministic collation;
/// - it has a `DISTINCT ON` whose keys are all such one-value expressions:
///   every row shares the key values, so it dedups to at most one;
/// - every `FROM` relation is a base table whose unique key is equated,
///   column by column, to constants, parameters, outer-query columns,
///   scalar subqueries uncorrelated with this level or columns of
///   already-determined relations — the `distinct` rule's "equalities to a
///   key" proof (see [`super::dedup`]), propagated until every relation is
///   determined — a single-row CTE, a `FROM` function that can't return
///   a set, a subquery the proof bounds to one row (`LATERAL` or not, or one
///   whose own `LIMIT` / `FETCH FIRST` is the constant `0` or `1` without
///   `WITH TIES`), or a `pg_catalog` system view with a key PostgreSQL
///   itself guarantees (see below);
/// - it is a plain `DISTINCT` whose targets are all fixed per evaluation:
///   literals, parameters or non-volatile expressions of them, with no
///   column reference or window function.
///
/// A row constructor equality `(a, b) = ($1, $2)` is the AND of its columns'
/// `=`; a one-element `IN` / `= ANY` is that `=`; and an unqualified
/// reference to an inner join's `USING` column is the join's left input's
/// (a LEFT join's left, a RIGHT join's right; a FULL join's `COALESCE`
/// gives up).
///
/// An outer join's nullable side may itself be a join tree, and it is at
/// most one row once every relation of it is determined: by the outer join's
/// `ON` (equating keys to the preserved side's values), by an inner join
/// nested in the side — its `ON` holds on every row the side emits — or by a
/// nested outer join's nullable side, once that join's preserved side is
/// determined. The preserved side itself must be determined first: before
/// that some of its rows match and others null-extend the side.
///
/// A CTE the statement's own `WITH` clause proves yields at most one row is
/// a relation with no key needed: it is determined from the start, may be
/// referenced more than once, and its columns are values a key equality may
/// read. CTEs are judged in declaration order, so a body may use the ones
/// before it; a reference to an unproven one makes the proof give up. A CTE
/// of a `WITH RECURSIVE` whose body never references its own name is judged
/// like a non-recursive one; a truly recursive CTE is a reference the proof
/// gives up on. A CTE's output columns are listed even when its body isn't
/// proven one row, and a `FROM` subquery's names likewise, so a nested
/// level's aggregate argument resolves against them and counts as that
/// level's aggregate ([`aggregate_is_this_level`]). A `FROM` function call
/// every overload of which is non-set-returning also yields exactly one row
/// (`ROWS FROM` of several such calls and `WITH ORDINALITY` included).
///
/// A `FROM` subquery is judged in PostgreSQL's namespace: a `LATERAL` one
/// sees the items to its left (a CTE reference, `FROM` subquery, `VALUES`
/// list or `FROM` function there is a value item whose columns' types are
/// known), and a plain one sees none of its own level's — only the levels
/// around it. A sublink (in the target list or `WHERE`) sees the whole
/// level. The nearest level a name resolves in decides; an ambiguous name
/// within one level, or an item whose columns aren't known, gives up.
///
/// A volatile call only matters as an equality's value operand, which
/// decides which row a key matches: [`super::dedup`] refuses a volatile one.
/// Volatility anywhere else — the target list, `ORDER BY`, another `WHERE`
/// conjunct, a DML's `SET` or `RETURNING` — leaves the row count alone. A
/// locking clause doesn't either: under EvalPlanQual each scan node returns
/// at most one tuple for the re-fetched row, so a recheck of a join still
/// yields at most one row (see `execScan.c`'s `ExecScanFetch`).
///
/// Anything else is `false`: a grouping construct other than a plain
/// `GROUP BY` / `GROUP BY ()`, a plain `GROUP BY` key that isn't one value,
/// every relation the proof can't see through (a view other than the trusted
/// `pg_catalog` system views, a subquery it can't prove one row, a function
/// that returns a set, an inheritance parent read with its children — a
/// plain reference, not `ONLY` — a foreign table), a set-returning call, a
/// `FULL JOIN` (two one-row sides still produce an unmatched row from each
/// when their keys differ), or an outer join whose nullable side has a
/// relation the proof doesn't determine.
///
/// The same "equalities to a key" fixed point backs the DML proofs: an
/// `UPDATE` / `DELETE` needs only its target determined — a `FROM` /
/// `USING` item the proof can't model is an opaque relation, and a
/// reference to one proves nothing — and a `MERGE` needs its target
/// determined by the `ON` condition and its source at most one row.
pub fn select_at_most_one_row(catalog: &PgCatalog, view: &QueryView, select: &SelectStmt) -> bool {
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    select_at_most_one_row_of(&ctx, select)
}

/// Whether two runs of `sql` (analyzed as `analyzed`) over the same rows
/// may pick different ones: a select whose `LIMIT`, `OFFSET` or `DISTINCT
/// ON` picks among rows its `ORDER BY` doesn't tell apart (its keys can tie,
/// or the proof can't tell, see [`order_ties`]), unless it has at most one
/// row to pick from. `FETCH … WITH TIES` without an `OFFSET` returns every
/// tie, which is no choice. For the pg_sanity oracles, which compare the
/// rows of two queries: picked rows can only be compared by their count.
#[cfg(feature = "pg_sanity")]
pub(crate) fn picks_rows_arbitrarily(
    catalog: &PgCatalog,
    sql: &str,
    analyzed: &crate::resolve::AnalyzedQuery,
) -> bool {
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return true;
    };
    let ctx = Ctx {
        sql,
        tree: &parsed.tree,
        catalog,
        analyzed,
    };
    let is_null = |node: &Node| matches!(node, Node::AConst(c) if c.isnull);
    let is_zero = |node: &Node| {
        matches!(node, Node::AConst(c)
            if !c.isnull && matches!(&c.val, Some(AConstValue::Integer(i)) if i.ival == 0))
    };
    parsed.tree.nodes().any(|(node, _)| {
        let NodeRef::SelectStmt(select) = node else {
            return false;
        };
        let distinct_on = matches!(select.distinct_clause.first(), Some(Some(_)));
        let limits = select
            .limit_count
            .as_ref()
            .is_some_and(|count| !is_null(count) && !is_zero(count));
        let offsets = select
            .limit_offset
            .as_ref()
            .is_some_and(|offset| !is_null(offset) && !is_zero(offset));
        if !(distinct_on || limits || offsets) {
            return false;
        }
        if !analyzed.spreads.is_empty() {
            return true;
        }
        if select.limit_option == LimitOption::WithTies && !offsets && !distinct_on {
            return false;
        }
        if !distinct_on && select_at_most_one_row_of(&ctx, select) {
            return false;
        }
        select.sort_clause.is_empty()
            || !(order_covers_output(select)
                || matches!(order_ties_in(&ctx, select), dedup::OrderTies::Unique))
    })
}

/// Whether `select`'s `ORDER BY` keys are its output columns (by position,
/// or by a name only one output column has) and cover every one: rows
/// that tie then show the same values (equal under the sort, if not always
/// byte for byte: `1.0` and `1.00`), whichever of them is picked.
#[cfg(feature = "pg_sanity")]
fn order_covers_output(select: &SelectStmt) -> bool {
    let mut first = select;
    while first.op != SetOperation::SetopNone {
        match first.larg.as_deref() {
            Some(larg) => first = larg,
            None => return false,
        }
    }
    let mut names: Vec<Option<&str>> = Vec::with_capacity(first.target_list.len());
    for target in &first.target_list {
        let Some(Node::ResTarget(target)) = target else {
            return false;
        };
        let column = match target.val.as_ref() {
            Some(Node::ColumnRef(c)) => match c.fields.last() {
                Some(Some(Node::String(name))) => Some(name.sval.as_str()),
                // `*` or `t.*`: the columns are unknown.
                _ => return false,
            },
            _ => None,
        };
        // Set operations take the first arm's names; PG resolves a bare
        // name in a plain select's ORDER BY to an output column first.
        names.push(if target.name.is_empty() {
            column
        } else {
            Some(target.name.as_str())
        });
    }
    let mut covered = vec![false; names.len()];
    for sort in &select.sort_clause {
        let Some(Node::SortBy(by)) = sort else {
            return false;
        };
        let at = match by.node.as_ref() {
            Some(Node::AConst(c)) => match &c.val {
                Some(AConstValue::Integer(i)) => {
                    usize::try_from(i.ival).ok().and_then(|i| i.checked_sub(1))
                }
                _ => None,
            },
            Some(Node::ColumnRef(c)) => match c.fields.as_slice() {
                [Some(Node::String(name))] => {
                    let mut at = names
                        .iter()
                        .enumerate()
                        .filter(|(_, n)| **n == Some(name.sval.as_str()));
                    match (at.next(), at.next()) {
                        (Some((i, _)), None) => Some(i),
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        };
        match at.and_then(|i| covered.get_mut(i)) {
            Some(slot) => *slot = true,
            None => return false,
        }
    }
    covered.iter().all(|&c| c)
}

/// [`select_at_most_one_row`] of `select`, judged against `ctx`'s tree.
fn select_at_most_one_row_of(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    let mut found = None;
    let env = CteEnv::default();
    for raw in &ctx.tree.stmts {
        if let Some(root) = raw.stmt.as_ref() {
            find_select(
                ctx,
                root.to_ref(),
                None,
                &env,
                select,
                SelectCheck::OneRow,
                &mut found,
            );
            if found.is_some() {
                break;
            }
        }
    }
    // A node from another tree: judge it without any outer level, with every
    // CTE name in this tree a reference the proof gives up on (the node may
    // be inside one, shadowing a table of the same name).
    found.unwrap_or_else(|| {
        let env = CteEnv::blocked(&dedup::cte_names(ctx.tree));
        select_at_most_one_row_in(ctx, select, &FromScope::opaque(None), &env)
    })
}

/// Whether `select` — a node of `ctx`'s tree at any nesting depth — is
/// error-free by [`QueryView::select_is_error_free`]'s proof.
///
/// The lint rules use it to withhold a fix, and the `distinct` and
/// `union_all` simplifications to withhold the rewrite itself: dropping a
/// `DISTINCT` or a `UNION`'s deduplication changes which rows PG evaluates,
/// so an expression that can raise there must keep the original query.
pub(super) fn select_is_error_free_in(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    let mut found = None;
    let env = CteEnv::default();
    for raw in &ctx.tree.stmts {
        if let Some(root) = raw.stmt.as_ref() {
            find_select(
                ctx,
                root.to_ref(),
                None,
                &env,
                select,
                SelectCheck::ErrorFree,
                &mut found,
            );
            if found.is_some() {
                break;
            }
        }
    }
    found.unwrap_or_else(|| {
        proof::error_free_select_allow_count(ctx, select, &FromScope::opaque(None))
    })
}

/// Whether the top-level statement of `view` provably yields at most one
/// row, counting its own `LIMIT` / `FETCH FIRST`.
///
/// A `SELECT` is at most one row when [`select_at_most_one_row`] proves it
/// or its `LIMIT` / `FETCH FIRST` is the constant `0` or `1` (without
/// `WITH TIES`). An `INSERT ... VALUES` with exactly one row is, whatever
/// its `ON CONFLICT`; `INSERT ... DEFAULT VALUES` is. An `INSERT ... SELECT`
/// is when its select is. An `UPDATE` / `DELETE` is when its target relation
/// is determined by its `WHERE` equalities and the `ON` facts of its
/// `FROM` / `USING` joins (a target row is written once however many
/// `FROM` / `USING` rows match it; those relations themselves need not be
/// determined, and one the proof can't model is an opaque relation that
/// only withholds facts). A `MERGE` is when its target is determined by a
/// key equality in its `ON` condition and its source is at most one row,
/// with no `WHEN NOT MATCHED BY SOURCE` clause (one source row then runs at
/// most one action, matched or inserted). Every data-modifying statement
/// also needs a target relation no rewrite rule can replace (see
/// [`dml_target_without_rules`]); anything the proof can't see through is
/// `false`.
///
/// The statement's own `WITH` clause provides its single-row CTEs, judged in
/// declaration order (see [`select_at_most_one_row`]).
pub fn statement_at_most_one_row(catalog: &PgCatalog, view: &QueryView) -> bool {
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    let Some(statement) = view.tree.stmts.first().and_then(|raw| raw.stmt.as_ref()) else {
        return false;
    };
    statement_at_most_one_row_in(&ctx, statement.to_ref(), &CteEnv::default(), None)
}

/// Whether `statement` — a statement node such as a `WITH` query's body, a
/// node of `view.tree` at any nesting depth — provably yields at most one
/// row by [`statement_at_most_one_row`]'s proof. It is judged without the
/// query levels and `WITH` queries around it: a reference to an outer column
/// or to any CTE of the tree proves nothing.
pub fn statement_node_at_most_one_row(
    catalog: &PgCatalog,
    view: &QueryView,
    statement: NodeRef<'_>,
) -> bool {
    if !view.analyzed.spreads.is_empty() {
        return false;
    }
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    let env = CteEnv::blocked(&dedup::cte_names(&view.tree));
    statement_at_most_one_row_in(&ctx, statement, &env, None)
}

/// Whether relation `relid` provably holds at most one row, so a statement
/// writing it writes at most one: a plain or partitioned table without
/// rewrite rules (a rule may write elsewhere) whose complete unique key a
/// validated CHECK fixes to one value, `id boolean PRIMARY KEY CHECK (id)`
/// (see [`dedup::singleton_table`]).
pub fn relation_holds_at_most_one_row(
    catalog: &PgCatalog,
    view: &QueryView,
    relid: crate::oid::PgClassOid,
) -> bool {
    let ctx = Ctx {
        sql: &view.sql,
        tree: &view.tree,
        catalog,
        analyzed: &view.analyzed,
    };
    catalog
        .pg_class
        .get(&relid)
        .is_some_and(|class| matches!(class.relkind, RelKind::Table | RelKind::Partitioned))
        && !catalog.lint_relation_has_rules(relid)
        && dedup::singleton_table(&ctx, relid)
}

// ── CTEs ────────────────────────────────────────────────────────────────────

/// The CTEs a statement's `WITH` clause makes visible: the environment
/// after it, and the one each body is judged in (the ones declared before
/// it).
struct VisibleCtes {
    after: CteEnv,
    bodies: Vec<CteEnv>,
}

/// Extend `env` with `with`'s CTEs, judging them in declaration order. A
/// recursive `WITH` (or a CTE that references itself) contributes no
/// single-row CTE.
///
/// `parent` is the scope of the query level around the one the clause
/// belongs to: a `WITH` written inside a sublink or subquery makes CTE
/// bodies that can read that level's columns, so their own aggregate with
/// no `GROUP BY` need not be theirs (see [`has_own_aggregate`]).
fn visible_ctes(
    ctx: &Ctx<'_>,
    env: &CteEnv,
    with: Option<&WithClause>,
    parent: Option<&FromScope<'_>>,
) -> VisibleCtes {
    let mut after = env.clone();
    let mut bodies = Vec::new();
    let Some(with) = with else {
        return VisibleCtes { after, bodies };
    };
    // In a `WITH RECURSIVE`, a body may read any CTE of the clause, a later
    // one included (PG orders them by their dependencies): every name is a
    // reference the proof gives up on until its own body is judged, so a
    // forward reference never falls through to a table of the same name.
    if with.recursive {
        for node in &with.ctes {
            if let Some(Node::CommonTableExpr(cte)) = node {
                after.insert(cte.ctename.clone(), None);
            }
        }
    }
    for node in &with.ctes {
        let Some(Node::CommonTableExpr(cte)) = node else {
            continue;
        };
        // `WITH RECURSIVE` only allows recursion; a CTE whose body never
        // references its own name is still an ordinary one. A body that does
        // (or a SEARCH / CYCLE clause) is a reference the proof gives up on,
        // like the whole level used to be.
        let recursive = with.recursive
            && (cte.search_clause.is_some()
                || cte.cycle_clause.is_some()
                || cte
                    .ctequery
                    .as_ref()
                    .is_some_and(|body| references_cte(body.to_ref(), &cte.ctename)));
        if recursive {
            after.insert(cte.ctename.clone(), None);
            bodies.push(after.clone());
            continue;
        }
        bodies.push(after.clone());
        let info = single_row_cte(ctx, cte, &after, parent);
        after.insert(cte.ctename.clone(), info);
    }
    VisibleCtes { after, bodies }
}

/// Whether `node` reads the CTE `name` as a relation of its own: a plain
/// `FROM` reference, however deeply nested (a nested query that shadows the
/// name only makes this give up more often).
fn references_cte(node: NodeRef<'_>, name: &str) -> bool {
    match node {
        NodeRef::RangeVar(range) => range.schemaname.is_empty() && range.relname == name,
        _ => node.children().any(|child| references_cte(child, name)),
    }
}

/// The CTE environment a FROM subquery's own `WITH` clause makes visible:
/// its CTEs shadow the enclosing level's, and its bodies are judged around
/// `parent`, the levels around the subquery (a CTE is analyzed before the
/// query's `FROM`, so it reads none of that level's own items). A CTE whose
/// body isn't one row is still listed for the columns a nested aggregate
/// argument can resolve against (see [`single_row_cte`]).
pub(super) fn subquery_cte_env(
    ctx: &Ctx<'_>,
    env: &CteEnv,
    select: &SelectStmt,
    parent: &FromScope<'_>,
) -> CteEnv {
    visible_ctes(ctx, env, select.with_clause.as_deref(), Some(parent)).after
}

/// Whether `cte`'s output columns are known, and whether its body — with
/// its `RETURNING` clause for a data-modifying statement — yields at most
/// one row by [`statement_at_most_one_row`]'s rules. `parent` is the scope
/// around the query level the `WITH` belongs to.
///
/// A CTE whose body isn't one row still lists its columns when they are
/// known: a reference to it is a relation the proof never determines, but a
/// nested level's aggregate argument can be placed on its columns.
fn single_row_cte(
    ctx: &Ctx<'_>,
    cte: &CommonTableExpr,
    env: &CteEnv,
    parent: Option<&FromScope<'_>>,
) -> Option<CteInfo> {
    if cte.search_clause.is_some() || cte.cycle_clause.is_some() {
        return None;
    }
    let body = cte.ctequery.as_ref()?.to_ref();
    let returns_rows = match body {
        NodeRef::SelectStmt(_) => true,
        NodeRef::InsertStmt(insert) => insert.returning_clause.is_some(),
        NodeRef::UpdateStmt(update) => update.returning_clause.is_some(),
        NodeRef::DeleteStmt(delete) => delete.returning_clause.is_some(),
        _ => false,
    };
    if !returns_rows {
        return None;
    }
    let mut columns = cte_output_columns(
        ctx,
        body,
        &visible_ctes(ctx, env, with_clause(body), parent).after,
    );
    for (column, alias) in columns.iter_mut().zip(&cte.aliascolnames) {
        let Some(Node::String(name)) = alias else {
            return None;
        };
        column.name = Some(name.sval.clone());
    }
    if cte.aliascolnames.len() > columns.len() {
        return None;
    }
    // A body whose output columns can't all be listed is a reference the
    // proof can't follow: a name it doesn't list may be the one a query uses.
    if columns.is_empty() {
        return None;
    }
    let single_row = statement_at_most_one_row_in(ctx, body, env, parent);
    Some(CteInfo {
        columns,
        single_row,
    })
}

/// The WITH clause a statement node carries.
fn with_clause(node: NodeRef<'_>) -> Option<&WithClause> {
    match node {
        NodeRef::SelectStmt(statement) => statement.with_clause.as_deref(),
        NodeRef::InsertStmt(statement) => statement.with_clause.as_deref(),
        NodeRef::UpdateStmt(statement) => statement.with_clause.as_deref(),
        NodeRef::DeleteStmt(statement) => statement.with_clause.as_deref(),
        NodeRef::MergeStmt(statement) => statement.with_clause.as_deref(),
        _ => None,
    }
}

/// The columns a CTE body's `RETURNING` clause or target list yields.
fn cte_output_columns(ctx: &Ctx<'_>, body: NodeRef<'_>, env: &CteEnv) -> Vec<CteColumn> {
    match body {
        NodeRef::SelectStmt(select) => select_output_columns(ctx, select, env, None),
        NodeRef::InsertStmt(insert) => returning_columns(
            ctx,
            insert.relation.as_deref(),
            &[],
            insert.returning_clause.as_deref(),
            env,
        ),
        NodeRef::UpdateStmt(update) => returning_columns(
            ctx,
            update.relation.as_deref(),
            &update.from_clause,
            update.returning_clause.as_deref(),
            env,
        ),
        NodeRef::DeleteStmt(delete) => returning_columns(
            ctx,
            delete.relation.as_deref(),
            &delete.using_clause,
            delete.returning_clause.as_deref(),
            env,
        ),
        _ => Vec::new(),
    }
}

/// The columns a `SELECT` body yields — a plain target list, a `VALUES` list
/// or a set operation's arms — with each name, type and whether its
/// collation compares bytewise. Used for a CTE's and a `FROM` subquery's
/// output columns. `parent` is the namespace around the body (for a
/// `LATERAL` subquery, the items to its left), which a column its own
/// `FROM` doesn't hold is read from.
pub(super) fn select_output_columns(
    ctx: &Ctx<'_>,
    select: &SelectStmt,
    env: &CteEnv,
    parent: Option<&FromScope<'_>>,
) -> Vec<CteColumn> {
    if select.op != SetOperation::SetopNone {
        let (Some(left), Some(right)) = (select.larg.as_deref(), select.rarg.as_deref()) else {
            return Vec::new();
        };
        let mut columns = select_output_columns(ctx, left, env, parent);
        let other = select_output_columns(ctx, right, env, parent);
        if columns.len() != other.len() {
            return Vec::new();
        }
        for (column, other) in columns.iter_mut().zip(&other) {
            if column.typ != other.typ || !column.deterministic || !other.deterministic {
                column.typ = None;
                column.deterministic = false;
            }
        }
        return columns;
    }
    if !select.values_lists.is_empty() {
        // A VALUES column's type is the common type of every row's value:
        // known only when each row's is the same known type under a
        // deterministic collation. PG coerces the rows to a common type this
        // doesn't model, so any other shape stays unknown.
        let mut rows = select.values_lists.iter();
        let Some(Node::List(first)) = rows.next().and_then(|node| node.as_ref()) else {
            return Vec::new();
        };
        let mut out: Vec<CteColumn> = first
            .items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let (typ, deterministic) = value_type(ctx, None, None, item.as_ref());
                CteColumn {
                    name: Some(format!("column{}", i + 1)),
                    typ,
                    deterministic,
                }
            })
            .collect();
        for row in rows {
            let Some(Node::List(list)) = row.as_ref() else {
                return Vec::new();
            };
            if list.items.len() != out.len() {
                return Vec::new();
            }
            for (column, item) in out.iter_mut().zip(&list.items) {
                let (typ, deterministic) = value_type(ctx, None, None, item.as_ref());
                if column.typ != typ || !column.deterministic || !deterministic {
                    column.typ = None;
                    column.deterministic = false;
                }
            }
        }
        return out;
    }
    // Columns are matched to the CTE's alias list by position, so a target
    // whose columns can't all be listed makes the whole list unknown (an
    // empty list: no column of the CTE takes part in a key equality).
    let root = FromScope::opaque(None);
    let scope = Scope::build_env(ctx, env, &select.from_clause, &root);
    let mut out = Vec::new();
    for target in &select.target_list {
        let Some(Node::ResTarget(target)) = target else {
            return Vec::new();
        };
        if target.val.is_none() {
            return Vec::new();
        }
        if composite_star(target.val.as_ref()) {
            match composite_star_columns(ctx, scope.as_ref(), parent, target.val.as_ref()) {
                Some(columns) => {
                    out.extend(columns);
                    continue;
                }
                None => return Vec::new(),
            }
        }
        let value = &target.val;
        if let Some(Node::ColumnRef(column)) = value
            && let Fields::Star(qualifier) = dedup::column_ref_fields(column)
        {
            let Some(scope) = scope.as_ref() else {
                return Vec::new();
            };
            let rels: Vec<usize> = match qualifier {
                // A bare `*` merges USING columns: its columns aren't listed.
                None if scope.joins.iter().any(|join| !join.using.is_empty()) => {
                    return Vec::new();
                }
                None => (0..scope.rels.len()).collect(),
                Some(qualifier) => match scope.rel_named(&qualifier) {
                    Some(r) => vec![r],
                    None => return Vec::new(),
                },
            };
            for r in rels {
                // A relation whose output names aren't all certain can't be
                // listed column by column.
                if !scope.rels[r].columns_known {
                    return Vec::new();
                }
                for (name, attnum) in &scope.rels[r].columns {
                    let (typ, deterministic) = scope.rels[r]
                        .column_info(ctx, *attnum)
                        .map_or((None, false), |(typ, deterministic)| {
                            (Some(typ), deterministic)
                        });
                    out.push(CteColumn {
                        name: Some(name.clone()),
                        typ,
                        deterministic,
                    });
                }
            }
            continue;
        }
        let (typ, deterministic) = value_type(ctx, scope.as_ref(), parent, value.as_ref());
        out.push(CteColumn {
            name: if target.name.is_empty() {
                output_name(value.as_ref())
            } else {
                Some(target.name.clone())
            },
            typ,
            deterministic,
        });
    }
    out
}

/// The columns a `RETURNING` clause yields. A star expands the target
/// table's columns with their types only when it is unqualified and there
/// is no `FROM` / `USING`, or when it is qualified by the target's name or
/// alias. Any other star — `s.*` of a `FROM` relation, or a bare `*` that
/// also merges the `FROM` relations' columns — is still part of a one-row
/// CTE, but its columns' types are unknown: a key equality can't read them.
fn returning_columns(
    ctx: &Ctx<'_>,
    relation: Option<&ast::RangeVar>,
    from: &[Option<ast::Node>],
    returning: Option<&ReturningClause>,
    env: &CteEnv,
) -> Vec<CteColumn> {
    let (Some(relation), Some(returning)) = (relation, returning) else {
        return Vec::new();
    };
    // As in `select_output_columns`: a target whose columns can't all be
    // listed, by position, makes the whole list unknown.
    if !returning.options.is_empty() {
        // `RETURNING WITH (OLD AS o, NEW AS n)` renames the row references.
        return Vec::new();
    }
    let scope = Scope::dml(ctx, env, relation, from);
    let mut out = Vec::new();
    for target in &returning.exprs {
        let Some(Node::ResTarget(target)) = target else {
            return Vec::new();
        };
        if target.val.is_none() || composite_star(target.val.as_ref()) {
            return Vec::new();
        }
        let value = &target.val;
        if let Some(Node::ColumnRef(column)) = value
            && let Some(qualifier) = star_ref(column)
        {
            let target_star = match qualifier {
                Some(qualifier) => scope
                    .as_ref()
                    .is_some_and(|scope| target_named(&scope.rels[0], qualifier)),
                None => from.is_empty(),
            };
            let Some(scope) = &scope else {
                return Vec::new();
            };
            if target_star {
                for (name, attnum) in &scope.rels[0].columns {
                    let (typ, deterministic) = scope.rels[0]
                        .column_info(ctx, *attnum)
                        .map_or((None, false), |(typ, deterministic)| {
                            (Some(typ), deterministic)
                        });
                    out.push(CteColumn {
                        name: Some(name.clone()),
                        typ,
                        deterministic,
                    });
                }
            } else {
                // Whose columns the star expands, with every type unknown.
                let rels: Vec<usize> = match qualifier {
                    Some(qualifier) => match scope.rel_named(qualifier) {
                        Some(r) => vec![r],
                        None => return Vec::new(),
                    },
                    None => (0..scope.rels.len()).collect(),
                };
                for r in rels {
                    // A relation whose output names aren't all certain can't
                    // be listed column by column.
                    if !scope.rels[r].columns_known {
                        return Vec::new();
                    }
                    for (name, _) in &scope.rels[r].columns {
                        out.push(CteColumn {
                            name: Some(name.clone()),
                            typ: None,
                            deterministic: false,
                        });
                    }
                }
            }
            continue;
        }
        let (typ, deterministic) = value_type(ctx, scope.as_ref(), None, value.as_ref());
        out.push(CteColumn {
            name: if target.name.is_empty() {
                output_name(value.as_ref())
            } else {
                Some(target.name.clone())
            },
            typ,
            deterministic,
        });
    }
    out
}

/// The qualifier of a star reference: `Some(None)` for `*`, `Some(Some(q))`
/// for `q.*` (or the table part of `schema.q.*`), `None` for anything else.
fn star_ref(column: &ast::ColumnRef) -> Option<Option<&str>> {
    let (last, names) = column.fields.split_last()?;
    if !matches!(last, Some(Node::AStar(_))) {
        return None;
    }
    match names {
        [] => Some(None),
        [Some(Node::String(string))] => Some(Some(string.sval.as_str())),
        // A schema-qualified star: not the plain target name/alias, so let
        // it expand no known relation (its columns stay unknown).
        _ => Some(Some("")),
    }
}

/// Whether the target relation is named by `qualifier`: its alias, or its
/// table name when it has none.
fn target_named(rel: &dedup::Rel, qualifier: &str) -> bool {
    qualifier == rel.refname || (!rel.aliased && qualifier == rel.relname)
}

/// The type of a value an output column exposes, when it is a column, a
/// parameter, a constant, a cast or a call of them: a collatable one
/// compares bytewise when its input's — a call's collatable arguments' —
/// collation does, and a type without collation always does (`bigint`,
/// `int`, `uuid`).
fn value_type(
    ctx: &Ctx<'_>,
    scope: Option<&Scope<'_>>,
    outer: Option<&FromScope<'_>>,
    value: Option<&ast::Node>,
) -> (Option<crate::oid::PgTypeOid>, bool) {
    match value {
        Some(Node::ColumnRef(column)) => {
            let (Some(scope), Fields::Names(names)) = (scope, dedup::column_ref_fields(column))
            else {
                return (None, false);
            };
            match scope.resolve(&names) {
                dedup::Col::Rel(r, attnum) => scope.rels[r]
                    .column_info(ctx, attnum)
                    .map_or((None, false), |(typ, deterministic)| {
                        (Some(typ), deterministic)
                    }),
                dedup::Col::Opaque => (None, false),
                // Not a column of the body's own FROM: the nearest level
                // around it that holds the name decides — unless the body
                // has a relation the qualifier names, which hides any
                // farther one.
                dedup::Col::Other => {
                    let qualifier = match names.as_slice() {
                        [_] => None,
                        [qualifier, _] | [_, qualifier, _] => Some(*qualifier),
                        _ => return (None, false),
                    };
                    if qualifier.is_some_and(|q| scope.rel_named(q).is_some()) {
                        return (None, false);
                    }
                    if let [name] = names.as_slice()
                        && let Some(typ) = whole_row_type(ctx, scope, outer, name)
                    {
                        // A row's equality compares its fields under their
                        // own collations: not known to be bytewise.
                        return (Some(typ), false);
                    }
                    outer
                        .and_then(|outer| outer.resolve_value(ctx, column))
                        .map_or((None, false), |(typ, deterministic)| {
                            (Some(typ), deterministic)
                        })
                }
            }
        }
        Some(Node::ParamRef(param)) => {
            let (typ, deterministic) = usize::try_from(param.number)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|index| ctx.analyzed.params.get(index))
                .map_or((None, false), |param| {
                    (
                        dedup::type_oid(ctx, &param.pg_type),
                        dedup::deterministic_type_collation(&param.pg_type),
                    )
                });
            // A derived output column never has type `unknown`.
            if typ == Some(oid::UNKNOWN) {
                (None, false)
            } else {
                (typ, deterministic)
            }
        }
        Some(Node::AConst(constant)) if !constant.isnull => match constant.val.as_ref() {
            Some(AConstValue::Integer(_)) => (Some(oid::INT4), true),
            Some(AConstValue::String(_)) => (Some(oid::TEXT), true),
            Some(AConstValue::Boolean(_)) => (Some(oid::BOOL), true),
            _ => (None, false),
        },
        Some(Node::TypeCast(cast)) => {
            let Some(type_name) = cast.type_name.as_ref() else {
                return (None, false);
            };
            // `%TYPE` and `SETOF` name something this doesn't resolve as a
            // plain type.
            if type_name.setof || type_name.pct_type {
                return (None, false);
            }
            // The cast's result type, an array's included (`int[]` is not
            // `int`: the operator PG picks follows the real type).
            let typ = dedup::type_name_oid(ctx, type_name);
            // A derived output column never has type `unknown`: PG resolves
            // an all-unknown VALUES / subquery column to `text`, and an
            // implicit user cast can then make it something else entirely
            // (`'1'::unknown` in a `text -> float8` comparison).
            if typ == Some(oid::UNKNOWN) {
                return (None, false);
            }
            // A cast to a collatable type keeps its input's collation (PG's
            // `exprCollation` reads a `TypeCast`'s from its argument, a
            // nondeterministic one included, which then wins over a
            // column's default), so it compares bytewise exactly when the
            // input does. A type without collation compares bytewise
            // whatever the input.
            match typ {
                Some(typ) if dedup::collatable_type(ctx, typ) => {
                    let (_, deterministic) = value_type(ctx, scope, outer, cast.arg.as_ref());
                    (Some(typ), deterministic)
                }
                Some(typ) => (Some(typ), true),
                None => (None, false),
            }
        }
        // A call's result: the routine its argument types resolve to. Its
        // collation is its collatable arguments' (PG derives a call's from
        // them), so it compares bytewise exactly when theirs do; a type
        // without collation does so whatever they are. An aggregate, window
        // or set-returning call is still one output column — of the
        // aggregate's, the window function's or the element's type.
        Some(Node::FuncCall(call)) => {
            let Some((schema, name)) = function_name(&call.funcname) else {
                return (None, false);
            };
            let Ok(notation) = crate::functions::CallNotation::of(call) else {
                return (None, false);
            };
            let mut types = Vec::with_capacity(call.args.len());
            let mut deterministic = true;
            for arg in &call.args {
                let arg_value = crate::functions::call_arg_value(arg.as_ref());
                let (arg_type, arg_deterministic) = value_type(ctx, scope, outer, arg_value);
                // An untyped literal argument is `unknown` to PG's function
                // resolution, whatever type it takes in an output column.
                let arg_type = match arg_value {
                    Some(Node::AConst(constant))
                        if matches!(constant.val, Some(AConstValue::String(_))) =>
                    {
                        oid::UNKNOWN
                    }
                    _ => match arg_type {
                        Some(arg_type) => arg_type,
                        None => return (None, false),
                    },
                };
                deterministic &= arg_deterministic || !dedup::collatable_type(ctx, arg_type);
                types.push(arg_type);
            }
            let Ok(resolved) = crate::functions::resolve_function(
                ctx.catalog,
                schema,
                name,
                &types,
                &notation,
                call.agg_star,
                None,
            ) else {
                return (None, false);
            };
            let typ = resolved.return_type_oid;
            // A polymorphic pseudo-type is no value's type.
            if crate::polymorphic::is_polymorphic(typ) {
                return (None, false);
            }
            let deterministic = deterministic || !dedup::collatable_type(ctx, typ);
            (Some(typ), deterministic)
        }
        // A `CASE` is its results' common type: known when every result
        // that isn't a bare NULL has the same known type (all-literal
        // results resolve to `text`, as one literal does), and deterministic
        // when every one's collation is (its collation is derived from
        // theirs).
        Some(Node::CaseExpr(case)) => {
            let results = case
                .args
                .iter()
                .map(|when| match when {
                    Some(Node::CaseWhen(when)) => Some(when.result.as_ref()),
                    _ => None,
                })
                .chain(std::iter::once(Some(case.defresult.as_ref())));
            let mut known: Option<(crate::oid::PgTypeOid, bool)> = None;
            for result in results {
                let Some(result) = result else {
                    return (None, false);
                };
                // A missing ELSE is NULL, and NULL takes the others' type.
                if result.is_none_or(|result| matches!(result, Node::AConst(c) if c.isnull)) {
                    continue;
                }
                let (Some(typ), deterministic) = value_type(ctx, scope, outer, result) else {
                    return (None, false);
                };
                known = match known {
                    None => Some((typ, deterministic)),
                    Some((other, other_deterministic)) if other == typ => {
                        Some((typ, deterministic && other_deterministic))
                    }
                    Some(_) => return (None, false),
                };
            }
            known.map_or((None, false), |(typ, deterministic)| {
                (Some(typ), deterministic)
            })
        }
        _ => (None, false),
    }
}

/// Whether a target is `(composite).*`, which expands to the composite's
/// fields: a list of its columns by position can't be made.
fn composite_star(value: Option<&ast::Node>) -> bool {
    matches!(value, Some(Node::AIndirection(indirection))
        if matches!(indirection.indirection.last(), Some(Some(Node::AStar(_)))))
}

/// The row type of a bare `name` that PG reads as a whole-row reference to
/// a base table of `scope`: no column of this level or of a level around it
/// may be called `name` (PG's `transformColumnRef` tries a column first, at
/// every level), and the level's relation named `name` is a table.
fn whole_row_type(
    ctx: &Ctx<'_>,
    scope: &Scope<'_>,
    outer: Option<&FromScope<'_>>,
    name: &str,
) -> Option<crate::oid::PgTypeOid> {
    let column_here = scope
        .rels
        .iter()
        .any(|rel| !rel.columns_known || rel.columns.iter().any(|(column, _)| column == name));
    if column_here || outer.is_some_and(|outer| outer.may_bind_column(name)) {
        return None;
    }
    let relid = scope.rels[scope.rel_named(name)?].oid?;
    let class = ctx.catalog.pg_class.get(&relid)?;
    if !matches!(class.relkind, RelKind::Table | RelKind::Partitioned) {
        return None;
    }
    class.reltype
}

/// The fields `(value).*` expands to, by name, type and whether their
/// collation compares bytewise, when `value` is a column reference whose
/// type ([`value_type`]) is a composite type: its live attributes in order.
pub(super) fn composite_star_columns(
    ctx: &Ctx<'_>,
    scope: Option<&Scope<'_>>,
    outer: Option<&FromScope<'_>>,
    value: Option<&ast::Node>,
) -> Option<Vec<CteColumn>> {
    let Some(Node::AIndirection(indirection)) = value else {
        return None;
    };
    if !matches!(indirection.indirection.as_slice(), [Some(Node::AStar(_))]) {
        return None;
    }
    let arg = indirection.arg.as_ref()?;
    if !matches!(arg, Node::ColumnRef(_)) {
        return None;
    }
    let typ = value_type(ctx, scope, outer, Some(arg)).0?;
    let ty = ctx.catalog.pg_type.get(&typ)?;
    if ty.typtype != crate::pg_catalog::TypType::Composite {
        return None;
    }
    let relid = ty.typrelid?;
    let mut attributes: Vec<_> = ctx
        .catalog
        .attributes_of(relid)
        .iter()
        .filter(|attribute| attribute.attnum > 0)
        .collect();
    attributes.sort_by_key(|attribute| attribute.attnum);
    let columns: Vec<CteColumn> = attributes
        .into_iter()
        .map(|attribute| CteColumn {
            name: Some(attribute.attname.clone()),
            typ: Some(attribute.atttypid),
            deterministic: dedup::deterministic(ctx.catalog, attribute.attcollation),
        })
        .collect();
    (!columns.is_empty()).then_some(columns)
}

/// The column name PG gives a target that has none written, when it is
/// certain (see [`crate::resolve::certain_colname`]).
fn output_name(value: Option<&ast::Node>) -> Option<String> {
    crate::resolve::certain_colname(value)
}

#[cfg(test)]
fn string_list(nodes: &[Option<ast::Node>]) -> Vec<&str> {
    nodes
        .iter()
        .filter_map(|node| match node {
            Some(Node::String(string)) => Some(string.sval.as_str()),
            _ => None,
        })
        .collect()
}

// ── Finding the node's outer scopes ─────────────────────────────────────────

/// What [`find_select`] runs on the target once it finds it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectCheck {
    /// [`select_at_most_one_row_in`].
    OneRow,
    /// [`proof::error_free_select_allow_count`] (the lint fix's proof).
    ErrorFree,
    /// [`dedup::order_ties`] is `Unique`, with the enclosing levels' columns
    /// as values.
    OrderUnique,
    /// [`dedup::distinct_on_output_determined`], with the enclosing levels'
    /// columns as values.
    DistinctOnOutput,
}

/// Search `node`'s subtree for `target`, giving each nested query level the
/// [`FromScope`]s and CTEs it is evaluated in. A level's `FROM` clause is
/// walked entry by entry ([`find_select_from`]): a `LATERAL` item sees the
/// items to its left of the same level, a plain `FROM` subquery none of its
/// own level's (only the levels around the clause), and a sublink the whole
/// level. Once found, run `check`'s proof with that scope and store the
/// answer in `out`.
fn find_select(
    ctx: &Ctx<'_>,
    node: NodeRef<'_>,
    parent: Option<&FromScope<'_>>,
    env: &CteEnv,
    target: &SelectStmt,
    check: SelectCheck,
    out: &mut Option<bool>,
) {
    if out.is_some() {
        return;
    }
    match node {
        NodeRef::SelectStmt(select) => {
            let visible = visible_ctes(ctx, env, select.with_clause.as_deref(), parent);
            if std::ptr::eq(select, target) {
                let scope = FromScope::of_select(ctx, select, parent);
                *out = Some(match check {
                    SelectCheck::OneRow => {
                        select_at_most_one_row_in(ctx, select, &scope, &visible.after)
                    }
                    SelectCheck::ErrorFree => {
                        proof::error_free_select_allow_count(ctx, select, &scope)
                    }
                    SelectCheck::OrderUnique => {
                        dedup::order_ties(ctx, &dedup::cte_names(ctx.tree), select, Some(&scope))
                            == dedup::OrderTies::Unique
                    }
                    SelectCheck::DistinctOnOutput => dedup::distinct_on_output_determined(
                        ctx,
                        &dedup::cte_names(ctx.tree),
                        select,
                        Some(&scope),
                    ),
                });
                return;
            }
            find_cte_bodies(
                ctx,
                select.with_clause.as_deref(),
                &visible.bodies,
                parent,
                target,
                check,
                out,
            );
            if select.op != SetOperation::SetopNone {
                for arm in [select.larg.as_deref(), select.rarg.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    find_select(
                        ctx,
                        NodeRef::SelectStmt(arm),
                        parent,
                        &visible.after,
                        target,
                        check,
                        out,
                    );
                }
                return;
            }
            let mut scope = FromScope::of_select(ctx, select, parent);
            // A nested level's proof reads this level's columns as fixed
            // values: a FROM subquery's or CTE's typed output columns too,
            // as the cardinality scope lists them.
            if matches!(check, SelectCheck::OneRow)
                && let Some(items) =
                    Scope::build_env(ctx, &visible.after, &select.from_clause, &scope)
                        .map(|level| level.items(ctx))
            {
                scope = scope.with_items(items);
            }
            for child in select_children(select) {
                find_select(ctx, child, Some(&scope), &visible.after, target, check, out);
            }
            // The FROM clause: each entry sees the items to its left in the
            // same FROM clause (a `LATERAL` item), never its own (a plain
            // FROM subquery).
            find_select_from(
                ctx,
                &select.from_clause,
                &[],
                parent,
                &visible.after,
                target,
                check,
                out,
            );
        }
        NodeRef::InsertStmt(insert) => {
            let visible = visible_ctes(ctx, env, insert.with_clause.as_deref(), parent);
            find_cte_bodies(
                ctx,
                insert.with_clause.as_deref(),
                &visible.bodies,
                parent,
                target,
                check,
                out,
            );
            let scope = FromScope::of_dml(ctx, insert.relation.as_deref(), &[], parent);
            for child in insert_children(insert) {
                find_select(ctx, child, Some(&scope), &visible.after, target, check, out);
            }
        }
        NodeRef::UpdateStmt(update) => {
            let visible = visible_ctes(ctx, env, update.with_clause.as_deref(), parent);
            find_cte_bodies(
                ctx,
                update.with_clause.as_deref(),
                &visible.bodies,
                parent,
                target,
                check,
                out,
            );
            let scope =
                FromScope::of_dml(ctx, update.relation.as_deref(), &update.from_clause, parent);
            for child in update_children(update) {
                find_select(ctx, child, Some(&scope), &visible.after, target, check, out);
            }
            find_select_from(
                ctx,
                &update.from_clause,
                &[],
                parent,
                &visible.after,
                target,
                check,
                out,
            );
        }
        NodeRef::DeleteStmt(delete) => {
            let visible = visible_ctes(ctx, env, delete.with_clause.as_deref(), parent);
            find_cte_bodies(
                ctx,
                delete.with_clause.as_deref(),
                &visible.bodies,
                parent,
                target,
                check,
                out,
            );
            let scope = FromScope::of_dml(
                ctx,
                delete.relation.as_deref(),
                &delete.using_clause,
                parent,
            );
            for child in delete_children(delete) {
                find_select(ctx, child, Some(&scope), &visible.after, target, check, out);
            }
            find_select_from(
                ctx,
                &delete.using_clause,
                &[],
                parent,
                &visible.after,
                target,
                check,
                out,
            );
        }
        NodeRef::MergeStmt(merge) => {
            let visible = visible_ctes(ctx, env, merge.with_clause.as_deref(), parent);
            find_cte_bodies(
                ctx,
                merge.with_clause.as_deref(),
                &visible.bodies,
                parent,
                target,
                check,
                out,
            );
            let source: &[Option<ast::Node>] = if merge.source_relation.is_some() {
                std::slice::from_ref(&merge.source_relation)
            } else {
                &[]
            };
            let scope = FromScope::of_dml(ctx, merge.relation.as_deref(), source, parent);
            for child in merge_children(merge) {
                find_select(ctx, child, Some(&scope), &visible.after, target, check, out);
            }
            find_select_from(ctx, source, &[], parent, &visible.after, target, check, out);
        }
        // A FROM subquery reached without its level's items to the left (a
        // DML `FROM` item, say): only the enclosing levels are visible,
        // which is what a non-`LATERAL` one sees; a `LATERAL` one may see
        // fewer items than PostgreSQL allows, giving up safely.
        NodeRef::RangeSubselect(sub) => {
            if let Some(Node::SelectStmt(select)) = sub.subquery.as_ref() {
                find_select(
                    ctx,
                    NodeRef::SelectStmt(select),
                    parent,
                    env,
                    target,
                    check,
                    out,
                );
            }
        }
        // A FROM function's arguments see only the enclosing levels here
        // (see above); a level's own items to its left are added by
        // [`find_select_from`].
        NodeRef::RangeFunction(_) => {
            for child in node.children() {
                find_select(ctx, child, parent, env, target, check, out);
            }
        }
        _ => {
            for child in node.children() {
                find_select(ctx, child, parent, env, target, check, out);
            }
        }
    }
}

/// Search a `SELECT`'s FROM clause for `target`, giving each entry the
/// [`FromScope`] PostgreSQL lets it read: the entries to its left of the
/// same `FROM` clause for a `LATERAL` item, and only the levels around the
/// clause (`level_parent`) for anything else.
#[allow(clippy::too_many_arguments)] // one per level's walker state
fn find_select_from<'n>(
    ctx: &Ctx<'_>,
    from: &'n [Option<ast::Node>],
    left: &[Option<&'n ast::Node>],
    level_parent: Option<&FromScope<'_>>,
    env: &CteEnv,
    target: &SelectStmt,
    check: SelectCheck,
    out: &mut Option<bool>,
) {
    let mut left = left.to_vec();
    for item in from {
        find_select_from_item(
            ctx,
            item.as_ref(),
            &left,
            level_parent,
            env,
            target,
            check,
            out,
        );
        left.push(item.as_ref());
    }
}

/// [`find_select_from`] for one FROM entry: a join is two levels' entries
/// with its own ON scope, a subquery or function a level nested in the
/// entries to its left.
#[allow(clippy::too_many_arguments)] // one per level's walker state
fn find_select_from_item<'n>(
    ctx: &Ctx<'_>,
    item: Option<&'n ast::Node>,
    left: &[Option<&'n ast::Node>],
    level_parent: Option<&FromScope<'_>>,
    env: &CteEnv,
    target: &SelectStmt,
    check: SelectCheck,
    out: &mut Option<bool>,
) {
    if out.is_some() {
        return;
    }
    match item {
        Some(Node::JoinExpr(join)) => {
            let mut join_left = left.to_vec();
            if join.larg.is_some() {
                let l = &join.larg;
                find_select_from_item(
                    ctx,
                    l.as_ref(),
                    &join_left,
                    level_parent,
                    env,
                    target,
                    check,
                    out,
                );
                join_left.push(l.as_ref());
            }
            if join.rarg.is_some() {
                let r = &join.rarg;
                find_select_from_item(
                    ctx,
                    r.as_ref(),
                    &join_left,
                    level_parent,
                    env,
                    target,
                    check,
                    out,
                );
            }
            // An ON condition sees its own join's two sides, not the other
            // FROM entries of the level.
            if let Some(quals) = join.quals.as_ref() {
                let sides: Vec<Option<&ast::Node>> = [&join.larg, &join.rarg]
                    .into_iter()
                    .filter(|n| n.is_some())
                    .map(Option::as_ref)
                    .collect();
                let scope = FromScope::of_items(ctx, &sides, level_parent);
                find_select(ctx, quals.to_ref(), Some(&scope), env, target, check, out);
            }
        }
        Some(Node::RangeSubselect(sub)) => {
            if let Some(Node::SelectStmt(select)) = sub.subquery.as_ref() {
                if sub.lateral {
                    let scope = FromScope::of_items_nested(ctx, left, level_parent);
                    find_select(
                        ctx,
                        NodeRef::SelectStmt(select),
                        Some(&scope),
                        env,
                        target,
                        check,
                        out,
                    );
                } else {
                    // No item of this level is visible, only the levels
                    // around it.
                    find_select(
                        ctx,
                        NodeRef::SelectStmt(select),
                        level_parent,
                        env,
                        target,
                        check,
                        out,
                    );
                }
            }
        }
        Some(Node::RangeFunction(_)) => {
            // `LATERAL` is a noise word before a function call: its
            // arguments already read the items to its left.
            let scope = FromScope::of_items_nested(ctx, left, level_parent);
            if let Some(root) = item {
                for child in root.to_ref().children() {
                    find_select(ctx, child, Some(&scope), env, target, check, out);
                }
            }
        }
        _ => {
            if let Some(root) = item {
                for child in root.to_ref().children() {
                    find_select(ctx, child, level_parent, env, target, check, out);
                }
            }
        }
    }
}

/// Search each CTE body in the environment of the CTEs before it.
fn find_cte_bodies(
    ctx: &Ctx<'_>,
    with: Option<&WithClause>,
    bodies: &[CteEnv],
    parent: Option<&FromScope<'_>>,
    target: &SelectStmt,
    check: SelectCheck,
    out: &mut Option<bool>,
) {
    let Some(with) = with else {
        return;
    };
    for (node, env) in with.ctes.iter().zip(bodies) {
        if let Some(Node::CommonTableExpr(cte)) = node
            && let Some(body) = cte.ctequery.as_ref()
        {
            find_select(ctx, body.to_ref(), parent, env, target, check, out);
        }
    }
}

/// A SELECT's direct children other than its own WITH clause and FROM
/// clause (which [`find_select_from`] walks with each entry's visibility).
fn select_children(select: &SelectStmt) -> Vec<NodeRef<'_>> {
    let mut out = Vec::new();
    for list in [
        &select.target_list,
        &select.group_clause,
        &select.window_clause,
        &select.values_lists,
        &select.sort_clause,
        &select.distinct_clause,
        &select.locking_clause,
    ] {
        out.extend(refs(list));
    }
    for node in [
        &select.where_clause,
        &select.having_clause,
        &select.limit_count,
        &select.limit_offset,
    ] {
        if let Some(node) = node.as_ref() {
            out.push(node.to_ref());
        }
    }
    out
}

fn insert_children(insert: &InsertStmt) -> Vec<NodeRef<'_>> {
    let mut out: Vec<NodeRef<'_>> = refs(&insert.cols).collect();
    if let Some(node) = insert.select_stmt.as_ref() {
        out.push(node.to_ref());
    }
    if let Some(conflict) = &insert.on_conflict_clause {
        out.push(NodeRef::OnConflictClause(conflict));
    }
    if let Some(returning) = &insert.returning_clause {
        out.push(NodeRef::ReturningClause(returning));
    }
    out
}

fn update_children(update: &UpdateStmt) -> Vec<NodeRef<'_>> {
    let mut out: Vec<NodeRef<'_>> = refs(&update.target_list).collect();
    if let Some(node) = update.where_clause.as_ref() {
        out.push(node.to_ref());
    }
    if let Some(returning) = &update.returning_clause {
        out.push(NodeRef::ReturningClause(returning));
    }
    out
}

fn delete_children(delete: &DeleteStmt) -> Vec<NodeRef<'_>> {
    let mut out: Vec<NodeRef<'_>> = Vec::new();
    if let Some(node) = delete.where_clause.as_ref() {
        out.push(node.to_ref());
    }
    if let Some(returning) = &delete.returning_clause {
        out.push(NodeRef::ReturningClause(returning));
    }
    out
}

fn merge_children(merge: &MergeStmt) -> Vec<NodeRef<'_>> {
    let mut out: Vec<NodeRef<'_>> = refs(&merge.merge_when_clauses).collect();
    if let Some(node) = merge.join_condition.as_ref() {
        out.push(node.to_ref());
    }
    if let Some(returning) = &merge.returning_clause {
        out.push(NodeRef::ReturningClause(returning));
    }
    out
}

// ── The SELECT proof ────────────────────────────────────────────────────────

/// Whether `statement` yields at most one row by [`select_at_most_one_row`]'s
/// rules, judged at the level `parent` encloses (`None` for the top level):
/// a CTE body written inside a nested `WITH` can read the columns around it,
/// so an aggregate there may belong to that outer level.
fn statement_at_most_one_row_in(
    ctx: &Ctx<'_>,
    statement: NodeRef<'_>,
    env: &CteEnv,
    parent: Option<&FromScope<'_>>,
) -> bool {
    let env = visible_ctes(ctx, env, with_clause(statement), parent).after;
    match statement {
        NodeRef::SelectStmt(select) => {
            let scope = FromScope::of_select(ctx, select, parent);
            select_at_most_one_row_in(ctx, select, &scope, &env) || limit_bounds_one(select)
        }
        NodeRef::InsertStmt(insert) => insert_at_most_one_row(ctx, insert, &env),
        NodeRef::UpdateStmt(update) => dml_at_most_one_row(
            ctx,
            &env,
            update.relation.as_deref(),
            &update.from_clause,
            update.where_clause.as_ref(),
        ),
        NodeRef::DeleteStmt(delete) => dml_at_most_one_row(
            ctx,
            &env,
            delete.relation.as_deref(),
            &delete.using_clause,
            delete.where_clause.as_ref(),
        ),
        NodeRef::MergeStmt(merge) => merge_at_most_one_row(ctx, merge, &env),
        _ => false,
    }
}

pub(super) fn select_at_most_one_row_in(
    ctx: &Ctx<'_>,
    select: &SelectStmt,
    outer: &FromScope<'_>,
    env: &CteEnv,
) -> bool {
    if select.into_clause.is_some() {
        return false;
    }
    if select.op != SetOperation::SetopNone {
        return exclusive_union_all(ctx, select, outer, env);
    }
    // `GROUP BY ()` is a single empty grouping set: one group, like an
    // aggregate without `GROUP BY`. Any other grouping construct —
    // `GROUPING SETS`, `ROLLUP`, `CUBE`, `GROUP BY DISTINCT` — multiplies or
    // redefines the groups in ways this proof doesn't follow.
    let empty_grouping_set = single_empty_grouping_set(select);
    let plain_group = select
        .group_clause
        .iter()
        .all(|group| !matches!(group, Some(Node::GroupingSet(_))));
    if select.group_distinct
        || (!select.group_clause.is_empty() && !empty_grouping_set && !plain_group)
    {
        return false;
    }
    // A set-returning call multiplies this level's rows wherever it runs:
    // the target list, a `FROM` function, an operator. A volatile call
    // elsewhere (a target, ORDER BY, another WHERE conjunct, a DML's SET or
    // RETURNING) doesn't: only an equality's value operand decides which row
    // a key matches, and [`dedup::Scope::cardinality_facts`] refuses a
    // volatile one.
    if has_set_returning(ctx, select) {
        return false;
    }
    // A plain `DISTINCT` whose targets are all one value per evaluation —
    // literals, parameters, non-volatile expressions of them, with no
    // column reference — deduplicates every row to at most one.
    if dedup::is_plain_distinct(select) && fixed_distinct_targets(ctx, select) {
        return true;
    }
    // A FULL JOIN emits the unmatched rows of both sides: two relations that
    // are each one row can still produce two (one from each side when their
    // join keys don't match), so no key equality bounds it.
    if has_full_join(&select.from_clause) {
        return false;
    }
    // A spread's row stands for any number of rows.
    if !select.values_lists.is_empty() {
        return select.from_clause.is_empty()
            && select.values_lists.len() == 1
            && !select
                .values_lists
                .iter()
                .flatten()
                .any(|row| contains_spread_param(ctx, row.to_ref()));
    }
    if select.from_clause.is_empty() {
        return true;
    }
    let grouped = !select.group_clause.is_empty() && !empty_grouping_set;
    if empty_grouping_set
        || (!grouped
            && (select.having_clause.is_some() || has_own_aggregate(ctx, select, env, outer)))
    {
        // One group, and nothing groups it further.
        return true;
    }
    let Some(scope) = Scope::build_env(ctx, env, &select.from_clause, outer) else {
        return false;
    };
    // A locking clause makes EvalPlanQual re-fetch a row's newest version
    // and recheck the query on it. That can't multiply the rows: each scan
    // node under EPQ returns at most one tuple for the re-fetched row
    // (`ExecScanFetch` in `execScan.c` substitutes the locked tuple or
    // returns a single `EvalPlanQualFetchRowMark` slot and then sets
    // `relsubs_done`), so a join of them still yields at most one row per
    // original row. Only the row equality facts limit the row count, which
    // they do below; the nullability inference keeps its own, stricter rules
    // for FK-referenced rows.
    let distinct_on = !dedup::is_plain_distinct(select) && !select.distinct_clause.is_empty();
    if grouped || distinct_on {
        let Some(determination) =
            determined_relations(ctx, select.where_clause.as_ref(), &scope, outer, env)
        else {
            return false;
        };
        // A plain `GROUP BY` with every key single-valued has one group. So
        // does a `DISTINCT ON` whose keys are all single-valued: the rows
        // dedup to one per key value, and there is only one.
        if grouped {
            return select.group_clause.iter().all(|group| {
                grouping_key_single_valued(ctx, &scope, &determination, group.as_ref(), true)
            });
        }
        if select.distinct_clause.iter().all(|key| {
            distinct_on_key_reads_input(select, key.as_ref())
                && grouping_key_single_valued(ctx, &scope, &determination, key.as_ref(), true)
        }) {
            return true;
        }
    }
    all_relations_determined(ctx, select, &scope, outer, env)
}

// ── Mutually exclusive UNION ALL branches ──────────────────────────────────

/// What a statement yielding a row implies about one CTE of the `WITH`
/// clause around it, by position: that the CTE yields a row (`true`), or
/// that it yields none (`false`).
type Guard = (usize, bool);

/// Whether `select` is a `UNION ALL` of two branches of at most one row each
/// that never both yield one: a row of one implies that a CTE of the
/// statement's own `WITH` yields a row, and a row of the other that the same
/// CTE yields none.
///
/// The CTE must be read once for the whole statement, so every reference
/// sees the same rows: it is not `NOT MATERIALIZED` (two references, one per
/// branch, make PG materialize it otherwise) and its name names no other CTE
/// of the statement. Data-modifying CTEs all run once, on the same
/// snapshot, so a branch reading one inherits what its rows imply.
fn exclusive_union_all(
    ctx: &Ctx<'_>,
    select: &SelectStmt,
    outer: &FromScope<'_>,
    env: &CteEnv,
) -> bool {
    if select.op != SetOperation::SetopUnion || !select.all {
        return false;
    }
    let (Some(left), Some(right)) = (select.larg.as_deref(), select.rarg.as_deref()) else {
        return false;
    };
    let Some(with) = select.with_clause.as_deref() else {
        return false;
    };
    if with.recursive {
        return false;
    }
    // A branch's own `WITH` isn't in `env`: it would shadow names.
    let one_row = |branch: &SelectStmt| {
        branch.with_clause.is_none() && {
            let scope = FromScope::of_select(ctx, branch, Some(outer));
            select_at_most_one_row_in(ctx, branch, &scope, env) || limit_bounds_one(branch)
        }
    };
    if !one_row(left) || !one_row(right) {
        return false;
    }
    let Some(guards) = Guards::of(ctx, with, env) else {
        return false;
    };
    let visible = guards.ctes.len();
    let right = guards.select(ctx, right, visible, env);
    guards
        .select(ctx, left, visible, env)
        .iter()
        .any(|&(cte, rows)| guards.read_once(cte) && right.contains(&(cte, !rows)))
}

/// A `WITH` clause's CTEs, with what a row of each body implies.
struct Guards<'q> {
    ctes: Vec<&'q CommonTableExpr>,
    /// The CTE's name is defined once in the whole statement: a reference
    /// spelling it can't be to a nested `WITH`'s CTE.
    unique: Vec<bool>,
    implied: Vec<Vec<Guard>>,
}

impl<'q> Guards<'q> {
    /// `env` is the environment after the clause: each body is judged with
    /// the CTEs from its own on given up on (a reference to a later one is to
    /// a table of that name).
    fn of(ctx: &Ctx<'_>, with: &'q WithClause, env: &CteEnv) -> Option<Guards<'q>> {
        let mut ctes = Vec::with_capacity(with.ctes.len());
        for node in &with.ctes {
            let Some(Node::CommonTableExpr(cte)) = node else {
                return None;
            };
            ctes.push(&**cte);
        }
        let unique = ctes
            .iter()
            .map(|cte| {
                ctx.tree
                    .nodes()
                    .filter(|(node, _)| {
                        matches!(node, NodeRef::CommonTableExpr(other) if other.ctename == cte.ctename)
                    })
                    .count()
                    == 1
            })
            .collect();
        let mut guards = Guards {
            ctes,
            unique,
            implied: Vec::new(),
        };
        for i in 0..guards.ctes.len() {
            let mut body_env = env.clone();
            for later in &guards.ctes[i..] {
                body_env.insert(later.ctename.clone(), None);
            }
            let implied = match guards.ctes[i].ctequery.as_ref() {
                Some(body) => guards.statement(ctx, body.to_ref(), i, &body_env),
                None => Vec::new(),
            };
            guards.implied.push(implied);
        }
        Some(guards)
    }

    /// Whether every reference to CTE `cte` reads the same rows: PG
    /// evaluates it once (see [`exclusive_union_all`]).
    fn read_once(&self, cte: usize) -> bool {
        let expr = self.ctes[cte];
        self.unique[cte] && !expr.cterecursive && expr.ctematerialized != ast::CteMaterialize::Never
    }

    /// The CTE among the first `visible` that an unqualified `name` reads.
    fn cte_named(&self, name: &str, visible: usize) -> Option<usize> {
        (0..visible).find(|&i| self.unique[i] && self.ctes[i].ctename == name)
    }

    /// What `statement` yielding a row implies, the first `visible` CTEs
    /// being in scope.
    fn statement(
        &self,
        ctx: &Ctx<'_>,
        statement: NodeRef<'_>,
        visible: usize,
        env: &CteEnv,
    ) -> Vec<Guard> {
        match statement {
            NodeRef::SelectStmt(select) => self.select(ctx, select, visible, env),
            // A returned row is a row of the source query, inserted or (`ON
            // CONFLICT DO UPDATE`) updated.
            NodeRef::InsertStmt(insert) => {
                let writable = insert
                    .relation
                    .as_deref()
                    .is_some_and(|relation| dml_target_without_rules(ctx, relation));
                match insert.select_stmt.as_ref() {
                    Some(Node::SelectStmt(select)) if writable && insert.with_clause.is_none() => {
                        self.select(ctx, select, visible, env)
                    }
                    _ => Vec::new(),
                }
            }
            NodeRef::UpdateStmt(update) if update.with_clause.is_none() => self.dml(
                ctx,
                update.relation.as_deref(),
                &update.from_clause,
                update.where_clause.as_ref(),
                visible,
                env,
            ),
            NodeRef::DeleteStmt(delete) if delete.with_clause.is_none() => self.dml(
                ctx,
                delete.relation.as_deref(),
                &delete.using_clause,
                delete.where_clause.as_ref(),
                visible,
                env,
            ),
            _ => Vec::new(),
        }
    }

    /// What a plain `SELECT` yielding a row implies: a row of each CTE its
    /// `FROM` reads where no outer join null-extends it, and what each
    /// `WHERE` conjunct (see [`Self::conjunct`]) implies. An aggregate,
    /// `GROUP BY` or `HAVING` query is refused: an aggregate yields its row
    /// from no input row at all.
    fn select(
        &self,
        ctx: &Ctx<'_>,
        select: &SelectStmt,
        visible: usize,
        env: &CteEnv,
    ) -> Vec<Guard> {
        if select.op != SetOperation::SetopNone
            || !select.values_lists.is_empty()
            || select.with_clause.is_some()
            || !select.group_clause.is_empty()
            || select.having_clause.is_some()
            || [
                &select.target_list,
                &select.sort_clause,
                &select.distinct_clause,
                &select.window_clause,
            ]
            .into_iter()
            .flatten()
            .flatten()
            .any(|node| may_aggregate(ctx, node))
        {
            return Vec::new();
        }
        let mut out = Vec::new();
        for item in &select.from_clause {
            self.item_guards(item.as_ref(), visible, &mut out);
        }
        let root = FromScope::opaque(None);
        let scope = Scope::build_env(ctx, env, &select.from_clause, &root);
        for conjunct in dedup::conjuncts(select.where_clause.as_ref()) {
            self.conjunct(ctx, conjunct, scope.as_ref(), visible, env, &mut out);
        }
        out
    }

    /// What an `UPDATE` / `DELETE` returning a row implies: a target row
    /// matched its `WHERE` and its `FROM` / `USING` items (every one an
    /// inner join with the target).
    fn dml(
        &self,
        ctx: &Ctx<'_>,
        relation: Option<&ast::RangeVar>,
        from: &[Option<Node>],
        where_clause: Option<&Node>,
        visible: usize,
        env: &CteEnv,
    ) -> Vec<Guard> {
        let Some(relation) = relation else {
            return Vec::new();
        };
        if !dml_target_without_rules(ctx, relation) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for item in from {
            self.item_guards(item.as_ref(), visible, &mut out);
        }
        let scope = Scope::dml(ctx, env, relation, from);
        for conjunct in dedup::conjuncts(where_clause) {
            self.conjunct(ctx, conjunct, scope.as_ref(), visible, env, &mut out);
        }
        out
    }

    /// The CTEs a `FROM` item reads on every row it yields: a CTE reference,
    /// and the sides of a join no outer join null-extends.
    fn item_guards(&self, item: Option<&Node>, visible: usize, out: &mut Vec<Guard>) {
        match item {
            Some(Node::RangeVar(range))
                if range.schemaname.is_empty() && range.catalogname.is_empty() =>
            {
                if let Some(cte) = self.cte_named(&range.relname, visible) {
                    out.push((cte, true));
                    out.extend(self.implied[cte].iter().copied());
                }
            }
            Some(Node::JoinExpr(join)) => match join.jointype {
                JoinType::JoinInner => {
                    self.item_guards(join.larg.as_ref(), visible, out);
                    self.item_guards(join.rarg.as_ref(), visible, out);
                }
                JoinType::JoinLeft => self.item_guards(join.larg.as_ref(), visible, out),
                JoinType::JoinRight => self.item_guards(join.rarg.as_ref(), visible, out),
                _ => {}
            },
            _ => {}
        }
    }

    /// What a `WHERE` conjunct holding implies: `EXISTS (q)` that `q`
    /// yields a row; `NOT EXISTS (SELECT … FROM c)` reading all of CTE `c`
    /// that `c` yields none; and a comparison through a strict operator
    /// (one the cardinality proof reads as an equality fact) with a scalar
    /// subquery operand that the subquery yields a row, since an empty one
    /// is NULL.
    fn conjunct(
        &self,
        ctx: &Ctx<'_>,
        conjunct: Option<&Node>,
        scope: Option<&Scope<'_>>,
        visible: usize,
        env: &CteEnv,
        out: &mut Vec<Guard>,
    ) {
        match conjunct {
            Some(Node::SubLink(sub)) if sub.sub_link_type == ast::SubLinkType::ExistsSublink => {
                if let Some(Node::SelectStmt(select)) = sub.subselect.as_ref() {
                    out.extend(self.select(ctx, select, visible, env));
                }
            }
            Some(Node::BoolExpr(not))
                if not.boolop == ast::BoolExprType::NotExpr && not.args.len() == 1 =>
            {
                if let Some(Node::SubLink(sub)) = not.args[0].as_ref()
                    && sub.sub_link_type == ast::SubLinkType::ExistsSublink
                    && let Some(Node::SelectStmt(select)) = sub.subselect.as_ref()
                    && let Some(cte) = self.reads_whole_cte(select, visible)
                {
                    out.push((cte, false));
                }
            }
            Some(Node::AExpr(expr)) if expr.kind == ast::AExprKind::AexprOp => {
                let Some(scope) = scope else {
                    return;
                };
                for side in [expr.lexpr.as_ref(), expr.rexpr.as_ref()] {
                    let Some(Node::SubLink(sub)) = side else {
                        continue;
                    };
                    let Some(Node::SelectStmt(select)) = sub.subselect.as_ref() else {
                        continue;
                    };
                    let root = FromScope::opaque(None);
                    if sub.sub_link_type == ast::SubLinkType::ExprSublink
                        && !scope
                            .cardinality_facts(ctx, conjunct, Some(&root), env)
                            .is_empty()
                    {
                        out.extend(self.select(ctx, select, visible, env));
                    }
                }
            }
            _ => {}
        }
    }

    /// The CTE `select` yields a row of whenever the CTE has one: `SELECT
    /// <constants or columns> FROM c` with no `WHERE`, grouping, ordering,
    /// window, `LIMIT`, `OFFSET` or locking.
    fn reads_whole_cte(&self, select: &SelectStmt, visible: usize) -> Option<usize> {
        if select.op != SetOperation::SetopNone
            || !select.values_lists.is_empty()
            || select.with_clause.is_some()
            || select.where_clause.is_some()
            || !select.group_clause.is_empty()
            || select.having_clause.is_some()
            || !select.sort_clause.is_empty()
            || select.limit_count.is_some()
            || select.limit_offset.is_some()
            || !select.locking_clause.is_empty()
            || !select.window_clause.is_empty()
        {
            return None;
        }
        let plain_targets = select.target_list.iter().all(|target| {
            matches!(
                target,
                Some(Node::ResTarget(target))
                    if matches!(target.val.as_ref(), Some(Node::AConst(_) | Node::ColumnRef(_)))
            )
        });
        if !plain_targets {
            return None;
        }
        match select.from_clause.as_slice() {
            [Some(Node::RangeVar(range))]
                if range.schemaname.is_empty() && range.catalogname.is_empty() =>
            {
                self.cte_named(&range.relname, visible)
            }
            _ => None,
        }
    }
}

/// Whether `node` may contain a call that makes its query level an
/// aggregate one: an aggregate syntax, a `GROUPING` call, or a call to a
/// name some routine of which is not a plain function. Nested subqueries
/// count too (an aggregate there can belong to this level).
fn may_aggregate(ctx: &Ctx<'_>, node: &Node) -> bool {
    node.nodes().any(|(node, _)| match node {
        NodeRef::GroupingFunc(_) => true,
        NodeRef::FuncCall(call) => {
            call.agg_star
                || call.agg_distinct
                || call.agg_within_group
                || call.agg_filter.is_some()
                || !call.agg_order.is_empty()
                || function_name(&call.funcname).is_none_or(|(schema, name)| {
                    ctx.catalog
                        .find_functions(schema, name)
                        .iter()
                        .any(|proc| proc.prokind != ProKind::Function)
                })
        }
        _ => false,
    })
}

/// Whether a plain `GROUP BY` / `DISTINCT ON` item is one value per
/// evaluation of its level, so every group / distinct key has one value:
/// a fixed expression (see [`fixed_per_evaluation`]), a plain column of a
/// determined relation that isn't on an outer join's nullable side, or a
/// plain column a level equality fixes to a fixed value (see
/// [`dedup::Scope::column_fixed_by_facts`]).
///
/// `positional` is `GROUP BY`'s: a bare integer constant there names a target
/// column, not a value.
fn grouping_key_single_valued(
    ctx: &Ctx<'_>,
    scope: &Scope<'_>,
    determination: &Determination,
    item: Option<&ast::Node>,
    positional: bool,
) -> bool {
    // `GROUP BY (a, b)` is the two items `a` and `b` (PG's
    // `flatten_grouping_sets`), each of them possibly a target position.
    if positional && let Some(items) = crate::grouping::implicit_row_items(item) {
        return items.iter().all(|item| {
            grouping_key_single_valued(ctx, scope, determination, item.as_ref(), positional)
        });
    }
    if positional
        && matches!(
            item,
            Some(Node::AConst(constant))
                if !constant.isnull && matches!(constant.val, Some(AConstValue::Integer(_)))
        )
    {
        return false;
    }
    if fixed_per_evaluation(ctx, item) {
        return true;
    }
    let Some((rel, attnum)) = plain_column(scope, item) else {
        return false;
    };
    if determination.known & (1 << rel) != 0 && !scope.rels[rel].nullable {
        return true;
    }
    scope.column_fixed_by_facts(
        ctx,
        rel,
        attnum,
        &determination.level_facts,
        determination.known,
    )
}

/// Whether a `DISTINCT ON` key is an expression over the input rows, as
/// [`grouping_key_single_valued`] reads it. PG resolves a `DISTINCT ON` key
/// like an `ORDER BY` one (`findTargetlistEntrySQL92`): a bare integer is a
/// target position (refused there through `positional`), and a bare name
/// that is an output column's name means that output column, even when an
/// input column has the same name. A target whose output name this can't
/// tell (`FigureColname` derives it from the expression) may be the one a
/// bare name means, so such a key is refused too.
fn distinct_on_key_reads_input(select: &SelectStmt, key: Option<&ast::Node>) -> bool {
    let Some(Node::ColumnRef(column)) = key else {
        return true;
    };
    let Fields::Names(names) = dedup::column_ref_fields(column) else {
        return true;
    };
    let [name] = names.as_slice() else {
        return true;
    };
    select.target_list.iter().all(|target| {
        let Some(Node::ResTarget(target)) = target else {
            return false;
        };
        let output = if target.name.is_empty() {
            output_name(target.val.as_ref())
        } else {
            Some(target.name.clone())
        };
        match output {
            // The key names this output column: fine only when the target
            // is that same bare input column.
            Some(output) if output == *name => matches!(
                target.val.as_ref(),
                Some(Node::ColumnRef(target_column))
                    if matches!(
                        dedup::column_ref_fields(target_column),
                        Fields::Names(target_names) if target_names.as_slice() == [*name]
                    )
            ),
            Some(_) => true,
            None => false,
        }
    })
}

/// The output columns, by attnum, a `SELECT DISTINCT ON` keys: at most one
/// of its rows has any one value of them. That holds when every key is a
/// plain input column ([`distinct_on_key_reads_input`]) the target list
/// also outputs as that same bare column, so the output column is the key's
/// value; `DISTINCT ON` keeps one row per key under the keys' default
/// equality, which no `ORDER BY … USING` replaces. A set-returning call at
/// the level (by any routine of its name, in any schema: a view body's names
/// were resolved under another `search_path`) is refused, as is a `*`
/// target, whose columns this can't count.
pub(super) fn distinct_on_output_key(ctx: &Ctx<'_>, select: &SelectStmt) -> Option<Vec<i16>> {
    if select.op != SetOperation::SetopNone
        || select.distinct_clause.is_empty()
        || dedup::is_plain_distinct(select)
        || select.target_list.iter().any(|target| {
            !matches!(target, Some(Node::ResTarget(target))
                if target.val.as_ref().is_some_and(|value| !is_star(value)))
        })
        || select.sort_clause.iter().any(|item| {
            !matches!(item, Some(Node::SortBy(by)) if by.sortby_dir != ast::SortByDir::SortbyUsing)
        })
        || may_return_set_in_any_schema(ctx, select)
    {
        return None;
    }
    let mut key = Vec::with_capacity(select.distinct_clause.len());
    for item in &select.distinct_clause {
        let Some(Node::ColumnRef(column)) = item else {
            return None;
        };
        let Fields::Names(names) = dedup::column_ref_fields(column) else {
            return None;
        };
        if !distinct_on_key_reads_input(select, item.as_ref()) {
            return None;
        }
        let position = select.target_list.iter().position(|target| {
            matches!(target, Some(Node::ResTarget(target))
                if matches!(target.val.as_ref(), Some(Node::ColumnRef(output))
                    if matches!(dedup::column_ref_fields(output),
                        Fields::Names(output) if output == names)))
        })?;
        key.push(i16::try_from(position + 1).ok()?);
    }
    Some(key)
}

/// Whether `value` is a `*` or `qualifier.*` target.
fn is_star(value: &Node) -> bool {
    matches!(value, Node::ColumnRef(column)
        if matches!(dedup::column_ref_fields(column), Fields::Star(_)))
}

/// [`has_set_returning`], counting every routine of a call's name in any
/// schema: a stored view body was resolved under the `search_path` of the
/// session that created it.
fn may_return_set_in_any_schema(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    if has_set_returning(ctx, select) {
        return true;
    }
    let mut stack: Vec<NodeRef<'_>> = Vec::new();
    stack.extend(refs(&select.target_list));
    stack.extend(refs(&select.from_clause));
    stack.extend(refs(&select.group_clause));
    stack.extend(refs(&select.window_clause));
    stack.extend(refs(&select.sort_clause));
    stack.extend(refs(&select.distinct_clause));
    for node in [
        &select.where_clause,
        &select.having_clause,
        &select.limit_count,
        &select.limit_offset,
    ] {
        if let Some(node) = node.as_ref() {
            stack.push(node.to_ref());
        }
    }
    while let Some(node) = stack.pop() {
        match node {
            NodeRef::SubLink(_) | NodeRef::RangeSubselect(_) | NodeRef::CommonTableExpr(_) => {
                continue;
            }
            NodeRef::FuncCall(call) => {
                let Some((_, name)) = function_name(&call.funcname) else {
                    return true;
                };
                if ctx
                    .catalog
                    .pg_proc
                    .values()
                    .any(|proc| proc.proname == name && proc.proretset)
                {
                    return true;
                }
            }
            _ => {}
        }
        stack.extend(node.children());
    }
    false
}

/// The relation and attnum a grouping / `DISTINCT ON` item is a plain
/// column of, resolved in this level's scope.
fn plain_column(scope: &Scope<'_>, item: Option<&ast::Node>) -> Option<(usize, i16)> {
    let Some(Node::ColumnRef(column)) = item else {
        return None;
    };
    let Fields::Names(names) = dedup::column_ref_fields(column) else {
        return None;
    };
    match scope.resolve(&names) {
        dedup::Col::Rel(rel, attnum) => Some((rel, attnum)),
        dedup::Col::Opaque | dedup::Col::Other => None,
    }
}

/// Whether `select` has exactly one `GROUP BY` item and it is the empty
/// grouping set (`GROUP BY ()`): one group over every input row.
fn single_empty_grouping_set(select: &SelectStmt) -> bool {
    let [group] = select.group_clause.as_slice() else {
        return false;
    };
    matches!(
        group,
        Some(Node::GroupingSet(set))
            if set.kind == GroupingSetKind::GroupingSetEmpty && set.content.is_empty()
    )
}

/// Whether every plain-`DISTINCT` target is one value per evaluation of this
/// level: a literal, a parameter, a clock reading or a non-volatile
/// expression of those, with no column reference, subquery or window
/// function. Rows that all evaluate to the same target values deduplicate to
/// at most one.
fn fixed_distinct_targets(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    select.target_list.iter().all(|target| {
        let Some(Node::ResTarget(target)) = target else {
            return false;
        };
        target.val.is_some() && fixed_per_evaluation(ctx, target.val.as_ref())
    })
}

/// Whether `value` evaluates to the same result on every row of a query
/// level: it reads no column and no nested query, and every call it makes is
/// non-volatile, non-aggregate and non-window.
fn fixed_per_evaluation(ctx: &Ctx<'_>, value: Option<&ast::Node>) -> bool {
    if proof::has_volatile(ctx, value) {
        return false;
    }
    let Some(root) = value else {
        return false;
    };
    let mut stack = vec![root.to_ref()];
    while let Some(node) = stack.pop() {
        match node {
            NodeRef::ColumnRef(_)
            | NodeRef::SubLink(_)
            | NodeRef::RangeSubselect(_)
            | NodeRef::CommonTableExpr(_)
            | NodeRef::SelectStmt(_)
            | NodeRef::RangeVar(_)
            | NodeRef::RangeFunction(_)
            | NodeRef::RangeTableSample(_) => return false,
            // A spread's placeholder stands for each of its items in turn.
            NodeRef::ParamRef(param) if is_spread_param(ctx, param.number) => return false,
            // A window function numbers the rows it sees, so it differs
            // from one row to the next even over constants.
            NodeRef::FuncCall(call) if call.over.is_some() => return false,
            // A call whose parameters aren't all spelled may leave one to a
            // volatile default (`nextval(…)`), evaluated per row.
            NodeRef::FuncCall(call) if !dedup::call_spells_every_parameter(ctx, call) => {
                return false;
            }
            // An aggregate is one value per group, not per evaluation:
            // `SELECT DISTINCT count(*) ... GROUP BY k` has a row per count.
            NodeRef::FuncCall(call)
                if call.agg_star
                    || call.agg_distinct
                    || call.agg_filter.is_some()
                    || !call.agg_order.is_empty()
                    || function_name(&call.funcname).is_none_or(|(schema, name)| {
                        ctx.catalog
                            .find_functions(schema, name)
                            .iter()
                            .any(|proc| proc.prokind == ProKind::Aggregate)
                    }) =>
            {
                return false;
            }
            _ => {}
        }
        stack.extend(node.children());
    }
    true
}

/// Whether `$number` is one of a spread's placeholders. The query this
/// proof reads has each `$..spread` written as one row of placeholders —
/// in a `VALUES` list for a rows spread, as an `IN` list for a list spread
/// (the only places a spread may be) — numbered after the regular
/// parameters. At run time that row is any number of rows (none included)
/// and that list any number of values, so such a placeholder is no single
/// value, and a `VALUES` row holding one no single row.
///
/// [`crate::resolve::AnalyzedQuery::params`] lists the regular parameters
/// only, so a spread's placeholder is any number past them.
pub(super) fn is_spread_param(ctx: &Ctx<'_>, number: i32) -> bool {
    !ctx.analyzed.spreads.is_empty()
        && usize::try_from(number).map_or(true, |number| number > ctx.analyzed.params.len())
}

/// Whether a spread's placeholder ([`is_spread_param`]) appears under `node`.
fn contains_spread_param(ctx: &Ctx<'_>, node: NodeRef<'_>) -> bool {
    match node {
        NodeRef::ParamRef(param) => is_spread_param(ctx, param.number),
        _ => node
            .children()
            .any(|child| contains_spread_param(ctx, child)),
    }
}

/// The [`NodeRef`]s of a list of AST nodes, skipping NULL cells.
fn refs(nodes: &[Option<ast::Node>]) -> impl Iterator<Item = NodeRef<'_>> {
    nodes
        .iter()
        .filter_map(|node| node.as_ref().map(|inner| inner.to_ref()))
}

/// Whether a call in `select`'s own level can multiply rows: a
/// set-returning function or operator in the target list, the `VALUES`
/// rows, a `FROM` function or any other expression. Nested queries have
/// their own rows and are skipped.
fn has_set_returning(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    let mut stack: Vec<NodeRef<'_>> = Vec::new();
    stack.extend(refs(&select.target_list));
    stack.extend(refs(&select.values_lists));
    stack.extend(refs(&select.from_clause));
    stack.extend(refs(&select.group_clause));
    stack.extend(refs(&select.window_clause));
    stack.extend(refs(&select.sort_clause));
    stack.extend(refs(&select.distinct_clause));
    for node in [
        &select.where_clause,
        &select.having_clause,
        &select.limit_count,
        &select.limit_offset,
    ] {
        if let Some(node) = node.as_ref() {
            stack.push(node.to_ref());
        }
    }
    while let Some(node) = stack.pop() {
        match node {
            NodeRef::SubLink(_) | NodeRef::RangeSubselect(_) | NodeRef::CommonTableExpr(_) => {
                continue;
            }
            NodeRef::FuncCall(call) => {
                let Some((schema, name)) = function_name(&call.funcname) else {
                    return true;
                };
                let procs = ctx.catalog.find_functions(schema, name);
                if procs.is_empty() || procs.iter().any(|proc| proc.proretset) {
                    return true;
                }
            }
            NodeRef::AExpr(expr) => {
                if let Some(name) = expr.name.iter().rev().find_map(|node| match node {
                    Some(Node::String(string)) => Some(string.sval.as_str()),
                    _ => None,
                }) && ctx.catalog.pg_operator.values().any(|operator| {
                    operator.oprname == name
                        && operator
                            .oprcode
                            .and_then(|code| ctx.catalog.pg_proc.get(&code))
                            .is_none_or(|proc| proc.proretset)
                }) {
                    return true;
                }
            }
            _ => {}
        }
        stack.extend(node.children());
    }
    false
}

/// Whether `select`'s own expressions call an aggregate that belongs to
/// this level (a window function over one doesn't count: `over` is set).
///
/// PG assigns an aggregate to the innermost query level its aggregated
/// arguments — arguments, ORDER BY and FILTER — read; with no column
/// reference at all (`count(*)`) that is the level it is written in. So
/// `count(outer.x)` inside a subquery is the outer level's aggregate and
/// does not collapse the subquery's rows, while `count(role)` over
/// `FROM (SELECT role …) s` or a CTE reference resolves in [`Scope`] and
/// collapses this level. Nested queries are separate levels; when one is
/// found inside the arguments this gives up (a reference there might still
/// bind to this level).
///
/// At a level no outer query encloses — the statement's own `SELECT`, a
/// top-level CTE body or set-operation branch (`outer.has_parent()` is
/// false) — there is no other level an aggregate written here could belong
/// to, whatever its arguments reference (a `FROM` subquery included): an
/// aggregate with no `GROUP BY` still collapses the level to one group.
fn has_own_aggregate(
    ctx: &Ctx<'_>,
    select: &SelectStmt,
    env: &CteEnv,
    outer: &FromScope<'_>,
) -> bool {
    let top_level = !outer.has_parent();
    let scope = (!top_level)
        .then(|| Scope::build_env(ctx, env, &select.from_clause, outer))
        .flatten();
    let mut stack: Vec<NodeRef<'_>> = Vec::new();
    for list in [
        &select.target_list,
        &select.group_clause,
        &select.sort_clause,
        &select.distinct_clause,
        &select.window_clause,
        &select.values_lists,
    ] {
        stack.extend(refs(list));
    }
    for node in [
        &select.having_clause,
        &select.limit_count,
        &select.limit_offset,
    ] {
        if let Some(node) = node.as_ref() {
            stack.push(node.to_ref());
        }
    }
    while let Some(node) = stack.pop() {
        match node {
            NodeRef::SubLink(_) | NodeRef::RangeSubselect(_) | NodeRef::CommonTableExpr(_) => {
                continue;
            }
            NodeRef::FuncCall(call) if call.over.is_none() => {
                let Some((schema, name)) = function_name(&call.funcname) else {
                    continue;
                };
                let procs = ctx.catalog.find_functions(schema, name);
                // Only when every overload is an aggregate: a same-named
                // scalar function would not collapse the rows.
                if !procs.is_empty()
                    && procs.iter().all(|proc| proc.prokind == ProKind::Aggregate)
                    && (top_level || aggregate_is_this_level(scope.as_ref(), call))
                {
                    return true;
                }
            }
            _ => {}
        }
        stack.extend(node.children());
    }
    false
}

/// Whether every column reference in aggregate call `call`'s aggregated
/// arguments (arguments, ORDER BY and FILTER) that binds at this level
/// resolves in `scope`, this select's own FROM — or the call has no
/// variable at all.
///
/// PG's `check_agg_arguments` places an aggregate at the lowest query level
/// any variable of it reads (arguments, FILTER and ORDER BY): one local
/// reference makes it this level's, however many outer columns the call
/// also reads. With no variable at all (`count(*)`) it belongs to the level
/// it is written in. A call whose references are all outer is the outer
/// level's aggregate and does not collapse this level's rows.
fn aggregate_is_this_level(scope: Option<&Scope<'_>>, call: &ast::FuncCall) -> bool {
    let sort_exprs = call
        .agg_order
        .iter()
        .filter_map(|node| match node.as_ref() {
            Some(Node::SortBy(by)) => by.node.as_ref(),
            other => other,
        });
    let mut stack: Vec<NodeRef<'_>> = call
        .args
        .iter()
        .filter_map(|n| n.as_ref().map(|inner| inner.to_ref()))
        .collect();
    stack.extend(sort_exprs.map(|inner| inner.to_ref()));
    stack.extend(call.agg_filter.as_ref().map(|inner| inner.to_ref()));
    let mut has_column = false;
    let mut resolved_locally = false;
    while let Some(node) = stack.pop() {
        match node {
            NodeRef::SubLink(_) => {
                // Only a subquery that reads no column can't hide a
                // reference to this level.
                if contains_column_ref(node) {
                    return false;
                }
                continue;
            }
            NodeRef::RangeSubselect(_) | NodeRef::CommonTableExpr(_) => return false,
            NodeRef::ColumnRef(column) => {
                has_column = true;
                let Fields::Names(names) = dedup::column_ref_fields(column) else {
                    return false;
                };
                if scope.is_some_and(|scope| matches!(scope.resolve(&names), dedup::Col::Rel(..))) {
                    resolved_locally = true;
                }
            }
            _ => {}
        }
        stack.extend(node.children());
    }
    !has_column || resolved_locally
}

/// Whether any column reference appears anywhere below `node`.
fn contains_column_ref(node: NodeRef<'_>) -> bool {
    match node {
        NodeRef::ColumnRef(_) => true,
        _ => node.children().any(contains_column_ref),
    }
}

/// Whether the FROM clause contains a FULL JOIN at any depth.
fn has_full_join(from: &[Option<ast::Node>]) -> bool {
    from.iter().any(|n| node_has_full_join(n.as_ref()))
}

fn node_has_full_join(item: Option<&ast::Node>) -> bool {
    match item {
        Some(Node::JoinExpr(join)) => {
            join.jointype == JoinType::JoinFull
                || [&join.larg, &join.rarg]
                    .into_iter()
                    .any(|n| node_has_full_join(n.as_ref()))
        }
        _ => false,
    }
}

/// The relations a relation-independent fixed point starts with: every
/// single-row CTE reference and every singleton table (one whose unique key
/// a validated CHECK fixes to one value, see [`dedup::singleton_table`]) is
/// already known to contribute at most one row.
fn starting_relations(ctx: &Ctx<'_>, scope: &Scope<'_>) -> u64 {
    let mut known = 0u64;
    for (r, rel) in scope.rels.iter().enumerate() {
        if rel.single_row || rel.oid.is_some_and(|oid| dedup::singleton_table(ctx, oid)) {
            known |= 1 << r;
        }
    }
    known
}

/// The relations of `scope` the key proof determines, with the level facts
/// (`WHERE` and non-null-extended inner-join `ON` equalities) that proved
/// them.
struct Determination {
    /// One bit per relation the proof determined.
    known: u64,
    /// One bit per relation of the scope.
    all: u64,
    level_facts: Vec<dedup::EqFact>,
}

/// A join, the equality facts its `ON` (or `USING`) yields, and its `ON`
/// conjuncts.
type JoinFacts<'j, 'a, 'q> = (
    &'j dedup::Join<'a>,
    Vec<dedup::EqFact>,
    Vec<Option<&'q ast::Node>>,
);

/// The relations of `scope` determined: a relation is determined when one of
/// its unique keys is equated to constants, parameters, outer-query columns
/// or already-determined relations. `WHERE` facts hold on every output row,
/// and so do the `ON` conjuncts of inner joins that no outer join
/// null-extends: an inner join only emits rows its condition matched.
/// A join's `ON` facts hold only on the rows it matches, so they may
/// determine an outer join's nullable side — never its preserved one; an
/// inner join inside an outer join's nullable side keeps that scoped
/// treatment too. A key may be equated partly by the `WHERE`, partly by
/// one join's `ON` and partly by another's: all of them hold on every row
/// the joins contribute.
///
/// An outer join's nullable side may itself be a join tree, and every
/// relation of it is a target of that join's `ON` facts: the side is one row
/// once each of its relations is (each relation is then at most one row, and
/// a join of at-most-one-row inputs is at most one row). An inner join
/// nested in the side matched on every row the side emits, so its own `ON`
/// determines its relations too; a nested outer join determines only its own
/// nullable side, and only once its preserved side is — what the outer
/// join's `ON` said about that preserved side never pins it, an unmatched
/// row has it too.
fn determined_relations(
    ctx: &Ctx<'_>,
    where_clause: Option<&ast::Node>,
    scope: &Scope<'_>,
    outer: &FromScope<'_>,
    env: &CteEnv,
) -> Option<Determination> {
    let n = scope.rels.len();
    if n == 0 || n > 63 {
        return None;
    }
    let all: u64 = (1u64 << n) - 1;
    // The level's facts: WHERE's, plus the ON conjuncts of every inner join
    // that isn't inside an outer join's nullable side (a null-extended row
    // never evaluates those, so there they only hold on matched rows and
    // stay with their join below).
    let mut level_conjuncts = dedup::conjuncts(where_clause);
    for join in &scope.joins {
        if join.kind == JoinType::JoinInner && !join.nullable {
            level_conjuncts.extend(dedup::conjuncts(join.quals));
        }
    }
    let level_facts: Vec<dedup::EqFact> = level_conjuncts
        .iter()
        .flat_map(|conjunct| scope.cardinality_facts(ctx, *conjunct, Some(outer), env))
        .collect();
    let join_facts: Vec<JoinFacts<'_, '_, '_>> = scope
        .joins
        .iter()
        .map(|join| {
            let conjuncts = dedup::conjuncts(join.quals);
            let mut facts = Vec::new();
            for conjunct in &conjuncts {
                facts.extend(scope.cardinality_facts(ctx, *conjunct, Some(outer), env));
            }
            for name in &join.using {
                facts.extend(scope.cardinality_using_facts(ctx, name, join.left, join.right));
            }
            (join, facts, conjuncts)
        })
        .collect();
    // What a relation needs determined before it is one fixed row of the
    // level: the items to its left when it may read them (a `LATERAL`
    // subquery or a `FROM` function is one row per row of theirs), and the
    // preserved side of every outer join that may null-extend it (until
    // that side is fixed, some rows match it and others null-extend it, and
    // an expression mapping NULL to a value, `quote_nullable`, differs
    // between them).
    let mut gate = vec![0u64; n];
    for (b, rel) in scope.rels.iter().enumerate() {
        if rel.reads_left {
            gate[b] |= (1u64 << b) - 1;
        }
    }
    for join in &scope.joins {
        let (nullable, preserved) = match join.kind {
            JoinType::JoinLeft => (join.right, join.left),
            JoinType::JoinRight => (join.left, join.right),
            JoinType::JoinFull => (join.rels(), join.rels()),
            _ => continue,
        };
        for (b, gate) in gate.iter_mut().enumerate() {
            if nullable & (1 << b) != 0 {
                *gate |= preserved & !(1u64 << b);
            }
        }
    }
    let ready = |b: usize, known: u64| gate[b] & !known == 0;
    let seeded = starting_relations(ctx, scope);
    let mut known = 0u64;
    loop {
        let before = known;
        for b in 0..n {
            if known & (1 << b) != 0 || !ready(b, known) {
                continue;
            }
            if seeded & (1 << b) != 0 {
                known |= 1 << b;
                continue;
            }
            let sources = PredicateSources {
                conjuncts: &level_conjuncts,
                facts: &level_facts,
            };
            if scope
                .key_equated_with(ctx, b, &level_facts, known, Some(&sources))
                .is_some()
            {
                known |= 1 << b;
            }
        }
        for (join, facts, conjuncts) in &join_facts {
            let (targets, allowed): (u64, u64) = match join.kind {
                typedpg_pg_query::ast::JoinType::JoinInner => {
                    (join.rels() & !known, known & join.rels())
                }
                // An outer join's nullable side is one fixed row only once
                // its preserved side is: before that, some preserved rows may
                // match it and others null-extend it, and an expression of
                // its columns that maps NULL to a value (`quote_nullable`)
                // then differs from row to row.
                //
                // Its `ON` may determine that whole side, every relation of
                // it: a side that is itself a join tree is one row when each
                // of its relations is (two one-row relations joined, however,
                // are still one row). A nested inner join then contributes
                // its own `ON` as facts for its relations (it matched on
                // every row of the side), and a nested outer join only its
                // nullable side once its preserved side is fixed — its own
                // arm below, with `targets` its nullable side.
                typedpg_pg_query::ast::JoinType::JoinLeft if join.left & !known == 0 => {
                    (join.right, join.left)
                }
                typedpg_pg_query::ast::JoinType::JoinRight if join.right & !known == 0 => {
                    (join.left, join.right)
                }
                typedpg_pg_query::ast::JoinType::JoinLeft
                | typedpg_pg_query::ast::JoinType::JoinRight => (0, 0),
                // Nothing an ON says bounds a FULL join's unmatched rows.
                _ => (0, 0),
            };
            if targets == 0 {
                continue;
            }
            let mut merged = facts.clone();
            merged.extend(level_facts.iter().cloned());
            let mut sources = conjuncts.clone();
            sources.extend(level_conjuncts.iter().copied());
            let sources = PredicateSources {
                conjuncts: &sources,
                facts: &merged,
            };
            for b in 0..n {
                if targets & (1 << b) == 0 || known & (1 << b) != 0 || !ready(b, known) {
                    continue;
                }
                let allowed = allowed & !(1 << b);
                if scope
                    .key_equated_with(ctx, b, &merged, allowed, Some(&sources))
                    .is_some()
                {
                    known |= 1 << b;
                }
            }
        }
        if known == before {
            break;
        }
    }
    Some(Determination {
        known,
        all,
        level_facts,
    })
}

/// Whether every relation of `scope` is determined (see
/// [`determined_relations`]).
fn all_relations_determined(
    ctx: &Ctx<'_>,
    select: &SelectStmt,
    scope: &Scope<'_>,
    outer: &FromScope<'_>,
    env: &CteEnv,
) -> bool {
    determined_relations(ctx, select.where_clause.as_ref(), scope, outer, env)
        .is_some_and(|determination| determination.known & determination.all == determination.all)
}

// ── Statements ──────────────────────────────────────────────────────────────

/// Whether a statement may write `relation` without a rewrite rule changing
/// what it returns: an ordinary (or partitioned) table with no rewrite rules.
///
/// A view is refused even when PostgreSQL would make it auto-updatable: DML
/// on it runs its `_RETURN` rule's query and the base table's own rules, and
/// an `INSTEAD OF` trigger decides how many rows the statement's `RETURNING`
/// clause yields. A table's `INSTEAD` rule likewise replaces the statement
/// (and its `RETURNING` list) with whatever its actions return, so no rule
/// at all is allowed. `DO ALSO` rules and triggers can add effects, but a
/// plain table without rewrite rules writes one row per source row.
fn dml_target_without_rules(ctx: &Ctx<'_>, relation: &ast::RangeVar) -> bool {
    if !relation.catalogname.is_empty() {
        return false;
    }
    let schema = (!relation.schemaname.is_empty()).then_some(relation.schemaname.as_str());
    let Some(class) = ctx.catalog.resolve_table(schema, &relation.relname) else {
        return false;
    };
    matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
        && !ctx.catalog.lint_relation_has_rules(class.oid)
}

/// `INSERT ... VALUES` with one row, `INSERT ... SELECT` whose select is at
/// most one row, or `INSERT ... DEFAULT VALUES` (exactly one row). Every
/// case also needs a target relation no rewrite rule can replace (see
/// [`dml_target_without_rules`]).
fn insert_at_most_one_row(ctx: &Ctx<'_>, insert: &InsertStmt, env: &CteEnv) -> bool {
    let Some(relation) = insert.relation.as_deref() else {
        return false;
    };
    if !dml_target_without_rules(ctx, relation) {
        return false;
    }
    let Some(node) = insert.select_stmt.as_ref() else {
        // `INSERT ... DEFAULT VALUES` writes exactly one row.
        return true;
    };
    let NodeRef::SelectStmt(select) = node.to_ref() else {
        return false;
    };
    // The source query's own `WITH` shadows the statement's CTE names, just
    // as it does in a FROM subquery.
    let env = visible_ctes(ctx, env, select.with_clause.as_deref(), None).after;
    let scope = FromScope::of_select(ctx, select, None);
    select_at_most_one_row_in(ctx, select, &scope, &env) || limit_bounds_one(select)
}

/// An `UPDATE ... FROM` / `DELETE ... USING` whose target relation is
/// determined by the `WHERE` and join `ON` fixed point (the same facts the
/// SELECT proof reads), the target counting as one more relation. A target
/// row is updated or deleted once however many `FROM` / `USING` rows match
/// it, so those other relations need not be determined: mapping their
/// columns into the target's key doesn't multiply the statement's output
/// rows. An item the scope can't model is opaque and simply withholds facts
/// (see [`Scope::dml`]).
fn dml_at_most_one_row(
    ctx: &Ctx<'_>,
    env: &CteEnv,
    relation: Option<&ast::RangeVar>,
    from: &[Option<ast::Node>],
    where_clause: Option<&ast::Node>,
) -> bool {
    let Some(relation) = relation else {
        return false;
    };
    if !dml_target_without_rules(ctx, relation) {
        return false;
    }
    let Some(scope) = Scope::dml(ctx, env, relation, from) else {
        return false;
    };
    let n = scope.rels.len();
    if n == 0 || n > 63 {
        return false;
    }
    let root = FromScope::opaque(None);
    let known = determined_relations(ctx, where_clause, &scope, &root, env)
        .map_or(0, |determination| determination.known);
    // Relation 0 is the target (`Scope::dml` adds it first).
    known & 1 == 1
}

/// A `MERGE` whose `RETURNING` yields at most one row: one source row
/// matches at most one target row by a unique key, and runs at most one
/// action for it (matched → update/delete, not matched → insert). Needs the
/// target to be an ordinary table, no `WHEN NOT MATCHED BY SOURCE` clause,
/// a source proven at most one row, and the target determined by a key
/// equality in the `ON` condition.
///
/// The source is a relation of the scope next to the target: a subquery
/// (`SELECT`, `VALUES`, a set operation) must be at most one row by
/// [`statement_at_most_one_row_in`], including its own constant `LIMIT 0` /
/// `1`; a CTE reference must be one of the statement's single-row CTEs. A
/// base table is never one row here (nothing filters it before the action).
fn merge_at_most_one_row(ctx: &Ctx<'_>, merge: &MergeStmt, env: &CteEnv) -> bool {
    let Some(relation) = merge.relation.as_deref() else {
        return false;
    };
    if !dml_target_without_rules(ctx, relation) {
        return false;
    }
    // `WHEN NOT MATCHED BY SOURCE` acts on target rows no source row
    // matched, so the source's row count no longer bounds the action count.
    if merge.merge_when_clauses.iter().any(|node| {
        matches!(
            node,
            Some(Node::MergeWhenClause(clause))
                if clause.match_kind == MergeMatchKind::MergeWhenNotMatchedBySource
        )
    }) {
        return false;
    }
    if merge.source_relation.is_none() {
        return false;
    }
    let source = &merge.source_relation;
    let Some(mut scope) = Scope::dml(ctx, env, relation, std::slice::from_ref(source)) else {
        return false;
    };
    if scope.rels.len() != 2 {
        return false;
    }
    match source.as_ref() {
        Some(Node::RangeSubselect(sub)) => {
            let Some(Node::SelectStmt(select)) = sub.subquery.as_ref() else {
                return false;
            };
            if !statement_at_most_one_row_in(ctx, NodeRef::SelectStmt(select), env, None) {
                return false;
            }
            scope.rels[1].single_row = true;
            // The subquery's output types, so an `ON` key equality can read
            // its columns. (The FROM-subquery typing may fill these in on
            // its own; doing it here keeps the MERGE proof independent.)
            let source_env = visible_ctes(ctx, env, select.with_clause.as_deref(), None).after;
            let columns = select_output_columns(ctx, select, &source_env, None);
            if columns.len() == scope.rels[1].columns.len() {
                scope.rels[1].cte_columns = columns
                    .iter()
                    .map(|column| (column.typ, column.deterministic))
                    .collect();
            }
        }
        // A CTE reference's one-row flag came from its definition; a base
        // table (or any other item) is not a single-row source.
        Some(Node::RangeVar(_)) => {}
        _ => return false,
    }
    if !scope.rels[1].single_row {
        return false;
    }
    let root = FromScope::opaque(None);
    let known = determined_relations(ctx, merge.join_condition.as_ref(), &scope, &root, env)
        .map_or(0, |determination| determination.known);
    // Relation 0 is the target (`Scope::dml` adds it first).
    known & 1 == 1
}

/// Whether `select`'s `LIMIT` / `FETCH FIRST` is the constant `0` or `1`
/// (without `WITH TIES`). Its `OFFSET` doesn't affect the bound.
pub(super) fn limit_bounds_one(select: &SelectStmt) -> bool {
    if select.limit_option == LimitOption::WithTies {
        return false;
    }
    matches!(
        select.limit_count.as_ref(),
        Some(Node::AConst(value))
            if !value.isnull
                && matches!(value.val, Some(AConstValue::Integer(count)) if count.ival == 0 || count.ival == 1)
    )
}

/// The last name of a function call, with its schema when written.
fn function_name(nodes: &[Option<ast::Node>]) -> Option<(Option<&str>, &str)> {
    let names: Vec<&str> = nodes
        .iter()
        .filter_map(|node| match node {
            Some(Node::String(string)) => Some(string.sval.as_str()),
            _ => None,
        })
        .collect();
    match names.as_slice() {
        [name] => Some((None, *name)),
        [schema, name] => Some((Some(*schema), *name)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> PgCatalog {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE orgs (id bigint PRIMARY KEY, name text NOT NULL);
             CREATE TABLE owners (
                id bigint PRIMARY KEY,
                tool_id bigint,
                email text UNIQUE,
                org_id bigint
             );
             CREATE TABLE tools (
                id bigint PRIMARY KEY,
                name text NOT NULL,
                owner_id bigint
             );
             CREATE TABLE cache (id bigint PRIMARY KEY, name text);
             CREATE TABLE users (
                id bigint PRIMARY KEY,
                org_id bigint REFERENCES orgs,
                name text,
                email text NOT NULL UNIQUE
             );
             CREATE TABLE memberships (
                user_id bigint NOT NULL,
                team_id bigint NOT NULL,
                PRIMARY KEY (user_id, team_id)
             );
             CREATE TABLE lines (a int NOT NULL, b int NOT NULL, UNIQUE (a, b));
             CREATE TABLE customers (id bigint PRIMARY KEY);
             CREATE TABLE orders (
                id bigint PRIMARY KEY,
                customer_id bigint NOT NULL REFERENCES customers
             );
             CREATE TABLE principals (id bigint PRIMARY KEY, label text);
             CREATE TABLE profiles (
                id bigint PRIMARY KEY,
                principal_id bigint NOT NULL UNIQUE,
                bio text
             );
             CREATE TABLE profile_settings (profile_id bigint PRIMARY KEY, theme text);
             CREATE TABLE loose_profiles (principal_id bigint NOT NULL, bio text);
             CREATE TABLE defaults (
                id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                v int DEFAULT 1 NOT NULL
             );
             CREATE TABLE partials (id int PRIMARY KEY, code text NOT NULL);
             CREATE UNIQUE INDEX ON partials (code) WHERE id > 0;
             CREATE TABLE deferred (
                code text NOT NULL UNIQUE DEFERRABLE INITIALLY IMMEDIATE
             );
             CREATE COLLATION ci (
                provider = icu, locale = 'und-u-ks-level2', deterministic = false
             );
             CREATE TABLE nondeterministic (
                id int PRIMARY KEY, code text COLLATE ci NOT NULL UNIQUE
             );
             CREATE TABLE secured (id int PRIMARY KEY);
             ALTER TABLE secured ENABLE ROW LEVEL SECURITY;
             CREATE TABLE parent (id int PRIMARY KEY);
             CREATE TABLE child () INHERITS (parent);
             CREATE TABLE partitioned (id int PRIMARY KEY) PARTITION BY RANGE (id);
             CREATE VIEW v AS SELECT id, name FROM users;
             CREATE TABLE conversations (
                id bigint PRIMARY KEY,
                next_seq bigint NOT NULL DEFAULT 1,
                tenant_id bigint NOT NULL,
                user_id bigint,
                updated_at timestamptz
             );
             CREATE TYPE conversation_event_type AS ENUM ('user_message', 'agent_message');
             CREATE TABLE events (
                tenant_id bigint NOT NULL,
                conversation_id bigint NOT NULL,
                seq bigint NOT NULL,
                type conversation_event_type,
                content text,
                created_at timestamptz,
                PRIMARY KEY (tenant_id, conversation_id, seq)
             );
             CREATE TABLE memory (
                id bigint,
                tenant_id bigint NOT NULL,
                user_id bigint NOT NULL,
                PRIMARY KEY (tenant_id, user_id)
             );
             CREATE TABLE things (
                id bigint PRIMARY KEY,
                other_id bigint,
                name text
             );
             CREATE TABLE other (id bigint PRIMARY KEY, note text);
             CREATE TYPE paint_color AS ENUM ('red', 'green');
             CREATE TABLE paints (
                id bigint PRIMARY KEY,
                shop text NOT NULL,
                color paint_color NOT NULL,
                UNIQUE (shop, color)
             );
             CREATE TABLE jobs (
                tenant_id bigint NOT NULL,
                model_id bigint NOT NULL,
                state text NOT NULL,
                PRIMARY KEY (tenant_id, model_id)
             );
             CREATE TABLE tool_calls (
                conversation_id bigint NOT NULL,
                tool_call_id bigint NOT NULL,
                type text NOT NULL
             );
             CREATE UNIQUE INDEX ON tool_calls (conversation_id, tool_call_id)
                WHERE type = 'tool_result';
             CREATE TABLE lanes (
                channel_id bigint NOT NULL,
                identity_id bigint NOT NULL,
                key text NOT NULL,
                archived_at timestamptz
             );
             CREATE UNIQUE INDEX ON lanes (channel_id, identity_id, key)
                WHERE archived_at IS NULL AND channel_id IS NOT NULL AND key IS NOT NULL;
             CREATE TABLE any_codes (code text NOT NULL, kind text NOT NULL);
             CREATE UNIQUE INDEX ON any_codes (code) WHERE kind IN ('a', 'b');
             CREATE UNIQUE INDEX ON any_codes (code) WHERE kind = ANY (ARRAY['c', 'd']);
             CREATE TABLE not_in_codes (conversation_id bigint NOT NULL, state text NOT NULL);
             CREATE UNIQUE INDEX ON not_in_codes (conversation_id)
                WHERE state NOT IN ('finished', 'abandoned');
             CREATE TABLE not_in_all_codes (conversation_id bigint NOT NULL, state text NOT NULL);
             CREATE UNIQUE INDEX ON not_in_all_codes (conversation_id)
                WHERE state <> ALL (ARRAY['finished', 'abandoned']);
             CREATE TABLE flags (code text NOT NULL, hidden boolean NOT NULL);
             CREATE UNIQUE INDEX ON flags (code) WHERE hidden;
             CREATE UNIQUE INDEX ON flags (code) WHERE NOT hidden;
             CREATE TABLE dst (id bigint PRIMARY KEY, z int);
             CREATE TABLE src (id bigint PRIMARY KEY, dst_id bigint);
             CREATE TABLE src_empty ();
             CREATE TABLE pairs (
                a bigint NOT NULL,
                b bigint NOT NULL,
                v text NOT NULL,
                PRIMARY KEY (a, b)
             );
             CREATE TABLE outer_rows (id int PRIMARY KEY, lookup bigint);
             CREATE TABLE inner_rows (id int PRIMARY KEY, lookup double precision);
             CREATE TABLE keys (id bigint PRIMARY KEY);
             CREATE TABLE inputs (id int);
             CREATE SEQUENCE picks;
             CREATE FUNCTION stable_fn(v bigint) RETURNS bigint STABLE LANGUAGE sql
                AS $$ SELECT v $$;
             CREATE FUNCTION pick(x bigint DEFAULT nextval('picks')) RETURNS bigint
                STABLE LANGUAGE sql AS $$ SELECT x $$;
             CREATE TABLE alias_partial (k int, active boolean, inactive boolean);
             CREATE UNIQUE INDEX ON alias_partial (k) WHERE active;",
        )
        .unwrap();
        db
    }

    fn view(db: &PgCatalog, sql: &str) -> QueryView {
        db.query_view(sql).unwrap()
    }

    fn top(view: &QueryView) -> &SelectStmt {
        match view.tree.stmts.first().and_then(|raw| raw.stmt.as_ref()) {
            Some(Node::SelectStmt(select)) => select,
            other => panic!("not a SELECT: {other:?}"),
        }
    }

    /// The SELECT inside the first target's `ARRAY(...)` sublink.
    fn array_select(select: &SelectStmt) -> &SelectStmt {
        let Some(Node::ResTarget(target)) = select.target_list[0].as_ref() else {
            panic!("not a target");
        };
        let Some(Node::SubLink(sub)) = target.val.as_ref() else {
            panic!("not an ARRAY sublink");
        };
        match sub.subselect.as_ref() {
            Some(Node::SelectStmt(inner)) => inner,
            other => panic!("not a SELECT: {other:?}"),
        }
    }

    #[track_caller]
    fn select_one(db: &PgCatalog, sql: &str) -> bool {
        let view = view(db, sql);
        select_at_most_one_row(db, &view, top(&view))
    }

    #[track_caller]
    fn statement_one(db: &PgCatalog, sql: &str) -> bool {
        let view = view(db, sql);
        statement_at_most_one_row(db, &view)
    }

    #[test]
    fn a_primary_key_equality_is_one_row() {
        let db = catalog();
        assert!(select_one(&db, "SELECT id, name FROM users WHERE id = $1"));
        assert!(select_one(&db, "SELECT id FROM users WHERE id = 1"));
        assert!(statement_one(
            &db,
            "SELECT id, name FROM users WHERE id = $1"
        ));
        // Still at most one row under a LIMIT the proof ignores.
        assert!(select_one(
            &db,
            "SELECT id FROM users WHERE id = $1 OFFSET 5"
        ));
    }

    #[test]
    fn a_fully_equated_composite_key_is_one_row() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT user_id FROM memberships WHERE user_id = $1 AND team_id = $2"
        ));
        assert!(select_one(
            &db,
            "SELECT a FROM lines WHERE a = $1 AND b = $2"
        ));
        assert!(!select_one(&db, "SELECT a FROM lines WHERE a = $1"));
    }

    #[test]
    fn a_unique_column_equality_is_one_row() {
        let db = catalog();
        assert!(select_one(&db, "SELECT id FROM users WHERE email = $1"));
    }

    #[test]
    fn an_enum_column_in_a_unique_key_is_one_row() {
        let db = catalog();
        // `color = …` resolves to the polymorphic `enum_eq(anyenum, anyenum)`,
        // the `enum_ops` family's btree equality: read as the column's type.
        assert!(select_one(
            &db,
            "SELECT id FROM paints WHERE shop = $1 AND color = 'red'"
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM paints WHERE shop = $1 AND color = $2"
        ));
        // Only part of the key: not one row.
        assert!(!select_one(&db, "SELECT id FROM paints WHERE shop = $1"));
        // Comparing the enum as text pins it too: a label names one value.
        assert!(select_one(
            &db,
            "SELECT id FROM paints WHERE shop = $1 AND color::text = 'red'"
        ));
        // A text comparison that isn't the text type's equality does not.
        assert!(!select_one(
            &db,
            "SELECT id FROM paints WHERE shop = $1 AND color::text LIKE 'red'"
        ));
    }

    #[test]
    fn allowlisted_system_views_prove_key_lookups() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT setting FROM pg_settings WHERE name = 'deadlock_timeout'"
        ));
        assert!(select_one(
            &db,
            "SELECT setting FROM pg_settings WHERE name = $1"
        ));
        assert!(select_one(
            &db,
            "SELECT rolname FROM pg_roles WHERE rolname = 'postgres'"
        ));
        assert!(select_one(
            &db,
            "SELECT rolname FROM pg_roles WHERE oid = 10"
        ));
        assert!(select_one(
            &db,
            "SELECT tablename FROM pg_tables \
             WHERE schemaname = 'public' AND tablename = 't'"
        ));
        assert!(select_one(
            &db,
            "SELECT viewname FROM pg_views \
             WHERE schemaname = 'public' AND viewname = 'v'"
        ));
        assert!(select_one(
            &db,
            "SELECT indexname FROM pg_indexes \
             WHERE schemaname = 'public' AND indexname = 'i'"
        ));
        assert!(select_one(
            &db,
            "SELECT usename FROM pg_user WHERE usename = 'postgres'"
        ));
        // A non-key column, an operator that isn't equality, and half a
        // composite key prove nothing.
        assert!(!select_one(
            &db,
            "SELECT setting FROM pg_settings WHERE category = 'x'"
        ));
        assert!(!select_one(
            &db,
            "SELECT setting FROM pg_settings WHERE name LIKE 'dead%'"
        ));
        assert!(!select_one(
            &db,
            "SELECT tablename FROM pg_tables WHERE schemaname = 'public'"
        ));
        // A statistics view has no key PostgreSQL promises.
        assert!(!select_one(
            &db,
            "SELECT pid FROM pg_stat_activity WHERE pid = 1"
        ));
    }

    #[test]
    fn a_replaced_system_view_is_not_trusted() {
        let mut db = catalog();
        let sql = "SELECT viewname FROM pg_views \
                   WHERE schemaname = 'public' AND viewname = 'v'";
        assert!(select_one(&db, sql));
        // `CREATE OR REPLACE VIEW` keeps the OID, so the allowlist still
        // finds the seeded object; its rows are whatever the replacement
        // selects now.
        db.apply_sql(
            "CREATE OR REPLACE VIEW pg_catalog.pg_views AS
             SELECT n.nspname AS schemaname, c.relname AS viewname,
                    pg_get_userbyid(c.relowner) AS viewowner,
                    pg_get_viewdef(c.oid) AS definition
             FROM pg_class c, pg_namespace n",
        )
        .unwrap();
        assert!(!select_one(&db, sql));
        // A system view the migrations didn't touch stays trusted.
        assert!(select_one(
            &db,
            "SELECT name FROM pg_settings WHERE name = 'deadlock_timeout'"
        ));
    }

    #[test]
    fn a_user_view_named_like_a_system_view_is_not_trusted() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE settings (name text NOT NULL, setting text NOT NULL);
             CREATE VIEW public.pg_settings AS SELECT name, setting FROM settings;",
        )
        .unwrap();
        // Same name, another schema: not the system view.
        assert!(!select_one(
            &db,
            "SELECT setting FROM public.pg_settings WHERE name = 'deadlock_timeout'"
        ));
        // Any other view stays a relation the proof can't see through.
        assert!(!select_one(&db, "SELECT name FROM v WHERE id = $1"));
    }

    #[test]
    fn a_stable_call_of_determined_columns_is_a_value() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE owners (id bigint PRIMARY KEY, team bigint NOT NULL, tool_id bigint);
             CREATE TABLE tools (id bigint PRIMARY KEY, name text NOT NULL);
             CREATE TABLE keyed (id bigint PRIMARY KEY, code text NOT NULL UNIQUE);
             CREATE TABLE a_keys (id bigint PRIMARY KEY);
             CREATE TABLE b_keys (id bigint PRIMARY KEY);
             CREATE SEQUENCE pick_seq;
             CREATE FUNCTION pick_tool(o bigint) RETURNS bigint STABLE LANGUAGE sql
                AS $$ SELECT tool_id FROM owners WHERE id = o $$;
             CREATE FUNCTION pick_tool_volatile(o bigint) RETURNS bigint VOLATILE LANGUAGE sql
                AS $$ SELECT tool_id FROM owners WHERE id = o $$;
             CREATE FUNCTION pick_tools(o bigint) RETURNS SETOF bigint STABLE LANGUAGE sql
                AS $$ SELECT tool_id FROM owners WHERE id = o $$;
             CREATE FUNCTION pick_default(o bigint DEFAULT nextval('pick_seq'))
                RETURNS bigint STABLE LANGUAGE sql AS $$ SELECT o $$;
             CREATE FUNCTION pick_named(a bigint, b bigint) RETURNS bigint STABLE LANGUAGE sql
                AS $$ SELECT a + b $$;
             CREATE FUNCTION pick_variadic(VARIADIC xs bigint[]) RETURNS bigint STABLE LANGUAGE sql
                AS $$ SELECT xs[1] $$;",
        )
        .unwrap();
        // The issue's repro: `t.id` is equated to a STABLE call of the
        // determined `o` row.
        assert!(select_one(
            &db,
            "SELECT o.id, t.name FROM owners o \
             LEFT JOIN tools t ON t.id = pick_tool(o.id) WHERE o.id = $1"
        ));
        // The same facts in a comma join.
        assert!(select_one(
            &db,
            "SELECT o.id, t.name FROM owners o, tools t \
             WHERE o.id = $1 AND t.id = pick_tool(o.id)"
        ));
        // A cast of a parameter, and of a literal.
        assert!(select_one(
            &db,
            "SELECT id FROM tools WHERE id = $1::bigint"
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM keyed WHERE code = 'a'::text"
        ));
        // An operator over accepted operands.
        assert!(select_one(
            &db,
            "SELECT id FROM tools WHERE id = ($1::bigint + 0)"
        ));
        // A parameter left to its default is replaced by the default
        // expression at the call site: `nextval` runs per evaluation, so the
        // value isn't fixed for the statement.
        assert!(!select_one(
            &db,
            "SELECT id FROM tools WHERE id = pick_default()"
        ));
        // Named notation may leave an earlier parameter to its default even
        // when the call spells `pronargs` arguments, so it isn't read.
        assert!(!select_one(
            &db,
            "SELECT id FROM tools WHERE id = pick_named(b => 1, a => 2)"
        ));
        // Every parameter spelled positionally, none defaulted: a value.
        assert!(select_one(
            &db,
            "SELECT id FROM tools WHERE id = pick_named(1, 2)"
        ));
        // A VARIADIC routine packs its arguments into an array through a
        // function this doesn't resolve, with or without the keyword.
        assert!(!select_one(
            &db,
            "SELECT id FROM tools WHERE id = pick_variadic(1)"
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM tools WHERE id = pick_variadic(VARIADIC ARRAY[1])"
        ));
        // A cast to a type with a typmod runs the type's length-coercion
        // function after the value is made; the bare type runs none.
        assert!(!select_one(
            &db,
            "SELECT id FROM keyed WHERE code = 'a'::varchar(10)"
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM keyed WHERE code = 'a'::varchar"
        ));
        // The issue's LATERAL form: the subquery is proven one row per
        // `o` row, so the LEFT JOIN yields at most one.
        let lateral = "SELECT o.id, x.name FROM owners o \
             LEFT JOIN LATERAL \
                (SELECT t.name FROM tools t WHERE t.id = pick_tool(o.id)) x ON true \
             WHERE o.id = $1";
        assert!(select_one(&db, lateral));
        assert!(statement_one(&db, lateral));
        // A LATERAL subquery the proof can't bound stays a give-up.
        assert!(!select_one(
            &db,
            "SELECT o.id, x.name FROM owners o \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t) x ON true \
             WHERE o.id = $1"
        ));
        // A LATERAL subquery's unqualified `id` is its own `USING`-merged
        // column, not the same-named outer `o.id`: `a.id = id` holds for
        // every pair the join matches, so the subquery returns a row per
        // pair and isn't one row.
        assert!(!select_one(
            &db,
            "SELECT o.id, x.id FROM owners o \
             JOIN LATERAL (SELECT a.id FROM a_keys a JOIN b_keys b USING (id) \
                           WHERE a.id = id AND b.id = a.id) x ON true \
             WHERE o.id = $1"
        ));
        // A LATERAL subquery with an aggregate of its own is one row.
        assert!(select_one(
            &db,
            "SELECT o.id, x.n FROM owners o \
             LEFT JOIN LATERAL (SELECT count(*) AS n FROM tools t) x ON true \
             WHERE o.id = $1"
        ));
        // A volatile call is re-evaluated per row pair: refused.
        assert!(!select_one(
            &db,
            "SELECT o.id, t.name FROM owners o \
             LEFT JOIN tools t ON t.id = pick_tool_volatile(o.id) WHERE o.id = $1"
        ));
        assert!(!select_one(
            &db,
            "SELECT o.id, t.name FROM owners o \
             LEFT JOIN tools t ON t.id = (random() * 10)::bigint WHERE o.id = $1"
        ));
        // A set-returning call multiplies rows wherever it runs.
        assert!(!select_one(
            &db,
            "SELECT pick_tools(o.id) FROM owners o WHERE o.id = $1"
        ));
    }

    #[test]
    fn an_inner_joins_on_facts_hold_at_the_level() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE owners (id bigint PRIMARY KEY, team bigint NOT NULL);
             CREATE TABLE kids (
                id bigint PRIMARY KEY,
                team bigint NOT NULL,
                slug text NOT NULL,
                UNIQUE (team, slug)
             );
             CREATE TABLE links (
                parent bigint NOT NULL,
                kid bigint NOT NULL,
                PRIMARY KEY (parent, kid)
             );
             CREATE TABLE a (id bigint PRIMARY KEY, k bigint);
             CREATE TABLE b (id bigint PRIMARY KEY, cid bigint, aid bigint, k bigint);
             CREATE TABLE c (id bigint PRIMARY KEY, k bigint);
             CREATE TABLE calls (
                conversation_id bigint NOT NULL,
                call_id bigint NOT NULL,
                type text NOT NULL
             );
             CREATE UNIQUE INDEX ON calls (conversation_id, call_id) WHERE type = 'result';
             CREATE TABLE sinks (call_id bigint PRIMARY KEY);",
        )
        .unwrap();
        // The issue's query: `l.kid = k.id` sits in `k`'s ON and `l.parent
        // = o.id` in `l`'s; both hold on every output row, so the key of
        // `links` can be completed from them.
        assert!(select_one(
            &db,
            "SELECT k.id FROM owners o \
             JOIN links l ON l.parent = o.id \
             JOIN kids k ON k.id = l.kid \
             WHERE o.id = $1 AND k.team = o.team AND k.slug = $2"
        ));
        // The same conditions with the joins in another order, and all in
        // WHERE.
        assert!(select_one(
            &db,
            "SELECT k.id FROM owners o \
             JOIN kids k ON k.team = o.team \
             JOIN links l ON l.parent = o.id AND l.kid = k.id \
             WHERE o.id = $1 AND k.slug = $2"
        ));
        assert!(select_one(
            &db,
            "SELECT k.id FROM owners o, links l, kids k \
             WHERE o.id = $1 AND l.parent = o.id AND k.id = l.kid \
               AND k.team = o.team AND k.slug = $2"
        ));
        // A parenthesized inner join's ON holds at this level too.
        assert!(select_one(
            &db,
            "SELECT k.id FROM owners o \
             JOIN (links l JOIN kids k ON k.id = l.kid) ON l.parent = o.id \
             WHERE o.id = $1 AND k.team = o.team AND k.slug = $2"
        ));
        // An inner join inside a LEFT join's nullable side keeps its scoped
        // treatment: its ON holds only on the rows the outer join matches —
        // and PG doesn't even let it reference the preserved side.
        assert!(!select_one(
            &db,
            "SELECT a.id FROM a \
             LEFT JOIN (b JOIN c ON c.id = b.cid AND c.k = b.k) ON b.aid = a.id \
             WHERE a.id = $1"
        ));
        // The same beneath a RIGHT join's nullable side, which is its left:
        // a null-extended row never evaluates the inner ON either.
        assert!(!select_one(
            &db,
            "SELECT a.id FROM (b JOIN c ON c.id = b.cid AND c.k = b.k) \
             RIGHT JOIN a ON b.aid = a.id \
             WHERE a.id = $1"
        ));
        // A partial index's predicate written in an inner join's ON holds
        // on every output row like one written in WHERE.
        assert!(select_one(
            &db,
            "SELECT c.call_id FROM calls c \
             JOIN sinks s ON s.call_id = c.call_id AND c.type = 'result' \
             WHERE c.conversation_id = $1 AND c.call_id = $2"
        ));
        assert!(!select_one(
            &db,
            "SELECT c.call_id FROM calls c \
             JOIN sinks s ON s.call_id = c.call_id AND c.type = 'other' \
             WHERE c.conversation_id = $1 AND c.call_id = $2"
        ));
    }

    #[test]
    fn a_join_determined_through_a_foreign_key_is_one_row() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT u.id, o.name FROM users u JOIN orgs o ON o.id = u.org_id WHERE u.id = $1"
        ));
        // The comma join spells the same fact in WHERE.
        assert!(select_one(
            &db,
            "SELECT u.id, o.name FROM users u, orgs o WHERE u.id = $1 AND o.id = u.org_id"
        ));
        // A USING join.
        assert!(select_one(
            &db,
            "SELECT u.id FROM users u JOIN orgs o USING (id) WHERE u.id = $1"
        ));
    }

    #[test]
    fn a_left_join_with_a_determined_nullable_side_is_one_row() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT o.name FROM orgs o LEFT JOIN users u ON u.id = o.id WHERE o.id = $1"
        ));
        // The nullable side matches many rows: not one row.
        assert!(!select_one(
            &db,
            "SELECT o.id FROM users u LEFT JOIN orders o ON o.customer_id = u.id WHERE u.id = $1"
        ));
    }

    #[test]
    fn an_outer_join_onto_a_determined_join_tree_is_one_row() {
        let db = catalog();
        // The one-row side pins `u`'s key, and `u`'s key the profile's
        // unique column: every relation of the nullable side is one row, so
        // the join is.
        for sql in [
            "SELECT pr.bio FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u JOIN profiles pr ON pr.principal_id = u.id) \
             ON u.id = q.p",
            // Two levels of inner joins inside the nullable side.
            "SELECT s.theme FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN ((principals u JOIN profiles pr ON pr.principal_id = u.id) \
                        JOIN profile_settings s ON s.profile_id = pr.id) \
             ON u.id = q.p",
            // A `LEFT` inside a `LEFT`: the nested join's nullable side is
            // fixed by its own `ON`, its preserved side by the outer one.
            "SELECT pr.bio FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u LEFT JOIN profiles pr ON pr.principal_id = u.id) \
             ON u.id = q.p",
            "SELECT s.theme FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN ((principals u JOIN profiles pr ON pr.principal_id = u.id) \
                        LEFT JOIN profile_settings s ON s.profile_id = pr.id) \
             ON u.id = q.p",
            // A nested `RIGHT` join: its preserved side is the one the outer
            // `ON` pins.
            "SELECT pr.bio FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (profiles pr RIGHT JOIN principals u ON pr.principal_id = u.id) \
             ON u.id = q.p",
            // The mirror: a `RIGHT` join onto the tree.
            "SELECT pr.bio FROM (principals u JOIN profiles pr ON pr.principal_id = u.id) \
             RIGHT JOIN (SELECT $1::bigint AS p) q ON u.id = q.p",
            // Pinning the nested relation's key instead fixes the join's
            // other relation through its `ON`.
            "SELECT u.label FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u JOIN profiles pr ON pr.principal_id = u.id) \
             ON pr.id = q.p",
        ] {
            assert!(select_one(&db, sql), "{sql}");
        }
        // The `WHERE` may still pin every relation of the side, as it may
        // pin one.
        assert!(select_one(
            &db,
            "SELECT u.label FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u JOIN profiles pr ON true) ON true \
             WHERE u.id = $2 AND pr.principal_id = $3",
        ));
        // A non-unique nested join column pins nothing.
        assert!(!select_one(
            &db,
            "SELECT lp.bio FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u JOIN loose_profiles lp ON lp.principal_id = u.id) \
             ON u.id = q.p",
        ));
        // A `FULL JOIN` in the nullable side emits an unmatched row from each
        // side when their keys differ.
        assert!(!select_one(
            &db,
            "SELECT pr.bio FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u FULL JOIN profiles pr ON pr.principal_id = u.id) \
             ON u.id = q.p",
        ));
        // The preserved side may hold many rows: a table is never fixed.
        assert!(!select_one(
            &db,
            "SELECT pr.bio FROM principals q \
             LEFT JOIN (principals u JOIN profiles pr ON pr.principal_id = u.id) \
             ON u.id = q.id",
        ));
        // The outer `ON` pins one relation of the nested join only: the other
        // may match many rows.
        assert!(!select_one(
            &db,
            "SELECT pr.bio FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u JOIN profiles pr ON true) ON u.id = q.p",
        ));
        // A nested outer join's `ON` never pins its preserved side: every `u`
        // row is kept there, matched or not.
        assert!(!select_one(
            &db,
            "SELECT u.label FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u LEFT JOIN profiles pr ON pr.principal_id = u.id \
                       AND u.id = $2) ON true",
        ));
        // Two unique columns equated to each other are still many pairs.
        assert!(!select_one(
            &db,
            "SELECT u.label FROM (SELECT $1::bigint AS p) q \
             LEFT JOIN (principals u JOIN profiles pr ON true) ON true \
             WHERE u.id = pr.principal_id",
        ));
    }

    #[test]
    fn a_correlated_outer_column_is_fixed() {
        let db = catalog();
        let outer = view(
            &db,
            "SELECT (SELECT name FROM users u WHERE u.id = o.id) FROM orgs o WHERE o.id = $1",
        );
        let selects: Vec<&SelectStmt> = outer
            .tree
            .nodes()
            .filter_map(|(node, _)| match node {
                NodeRef::SelectStmt(select) => Some(select),
                _ => None,
            })
            .collect();
        assert_eq!(selects.len(), 2);
        assert!(select_at_most_one_row(&db, &outer, selects[1]));
        // An outer column alone, without the equality, determines nothing.
        let inner = view(
            &db,
            "SELECT (SELECT name FROM users u WHERE u.id = u.id) FROM orgs o WHERE o.id = $1",
        );
        let selects: Vec<&SelectStmt> = inner
            .tree
            .nodes()
            .filter_map(|(node, _)| match node {
                NodeRef::SelectStmt(select) => Some(select),
                _ => None,
            })
            .collect();
        assert!(!select_at_most_one_row(&db, &inner, selects[1]));
    }

    /// Whether the first scalar sublink's select of `sql` is one row.
    #[track_caller]
    fn sublink_one(db: &PgCatalog, sql: &str) -> bool {
        let view = view(db, sql);
        let select = view
            .tree
            .nodes()
            .find_map(|(node, _)| match node {
                NodeRef::SubLink(sub) if sub.sub_link_type == ast::SubLinkType::ExprSublink => {
                    match sub.subselect.as_ref() {
                        Some(Node::SelectStmt(select)) => Some(&**select),
                        _ => None,
                    }
                }
                _ => None,
            })
            .expect("a scalar sublink");
        select_at_most_one_row(db, &view, select)
    }

    #[test]
    fn an_outer_expression_column_pins_a_key() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE accounts (id uuid PRIMARY KEY, gid text);
             CREATE TABLE grant_renewals (
                grant_id text PRIMARY KEY,
                acquired_at timestamptz,
                note text
             );
             CREATE FUNCTION grant_of(a uuid) RETURNS text STABLE LANGUAGE sql
                AS $$ SELECT a::text $$;",
        )
        .unwrap();
        // A CTE's or a FROM subquery's column holding an expression is one
        // value per evaluation like a plain column: the subquery's key
        // equality to it pins the key.
        for sql in [
            "WITH standing AS (SELECT id, grant_of(id) AS grant_id \
                               FROM accounts WHERE id = $1) \
             SELECT (SELECT g.acquired_at FROM grant_renewals g \
                     WHERE g.grant_id = s.grant_id) FROM standing s",
            "SELECT (SELECT g.acquired_at FROM grant_renewals g \
                     WHERE g.grant_id = s.grant_id) \
             FROM (SELECT id, grant_of(id) AS grant_id FROM accounts WHERE id = $1) s",
            // A cast to `text` keeps its input's (the default) collation.
            "WITH standing AS (SELECT id, gid::text AS grant_id \
                               FROM accounts WHERE id = $1) \
             SELECT (SELECT g.acquired_at FROM grant_renewals g \
                     WHERE g.grant_id = s.grant_id) FROM standing s",
        ] {
            assert!(sublink_one(&db, sql), "{sql}");
        }
        // An expression whose type the proof doesn't resolve still gives up.
        assert!(!sublink_one(
            &db,
            "WITH standing AS (SELECT id, (grant_of(id) || '-x') AS grant_id \
                               FROM accounts WHERE id = $1) \
             SELECT (SELECT g.acquired_at FROM grant_renewals g \
                     WHERE g.grant_id = s.grant_id) FROM standing s",
        ));
        // So does an equality on a column that is no key.
        assert!(!sublink_one(
            &db,
            "WITH standing AS (SELECT id, grant_of(id) AS grant_id \
                               FROM accounts WHERE id = $1) \
             SELECT (SELECT g.acquired_at FROM grant_renewals g \
                     WHERE g.note = s.grant_id) FROM standing s",
        ));
    }

    #[test]
    fn an_outer_subscript_pins_a_key() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE batches (
                id bigint PRIMARY KEY,
                item_ids bigint[],
                grid bigint[][],
                tag_names text[]
             );
             CREATE TABLE items (id bigint PRIMARY KEY, label text);
             CREATE TABLE id_sets (ids bigint[] NOT NULL UNIQUE);",
        )
        .unwrap();
        // A subscript of an outer column is one value per evaluation like
        // the column itself: one element of a fixed array, one sub-array of
        // it for a slice. An expression over it is one value too.
        for sql in [
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = b.item_ids[1]) FROM batches b",
            // `(x)[1]` is the same node as `x[1]`.
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = (b.item_ids)[1]) FROM batches b",
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = b.item_ids[1] + 0) FROM batches b",
            // A non-volatile call as the subscript is one value too.
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = b.item_ids[abs(-1)]) FROM batches b",
            // Two dimensions, a subscript of a slice, and a slice of the
            // array type itself.
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = b.grid[1][2]) FROM batches b",
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = (b.grid[1:2])[1][1]) FROM batches b",
            "SELECT (SELECT s.ids FROM id_sets s \
             WHERE s.ids = b.item_ids[1:2]) FROM batches b",
        ] {
            assert!(sublink_one(&db, sql), "{sql}");
        }
        // A subscript the proof doesn't read as one value, and a column that
        // is no key, still prove nothing.
        for sql in [
            // A volatile subscript: a different index on each evaluation.
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = b.item_ids[random()::int]) FROM batches b",
            // A subscript that reads the relation the key belongs to.
            "SELECT (SELECT i.label FROM items i \
             WHERE i.id = b.item_ids[i.id::int]) FROM batches b",
            "SELECT (SELECT i.label FROM items i \
             WHERE i.label = b.tag_names[1]) FROM batches b",
        ] {
            assert!(!sublink_one(&db, sql), "{sql}");
        }
        // The system catalogs' own keys: `pg_attribute`'s (attrelid, attnum)
        // is pinned by a row of `pg_constraint`, whose key columns an outer
        // row fixes.
        for sql in [
            "SELECT (SELECT a.attname FROM pg_attribute a \
             WHERE a.attrelid = fk.conrelid AND a.attnum = fk.conkey[1]) FROM pg_constraint fk",
            "SELECT (SELECT a.attname FROM pg_attribute a \
             WHERE a.attrelid = fk.conrelid AND a.attnum = fk.confkey[1] + 0) FROM pg_constraint fk",
        ] {
            assert!(sublink_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn a_join_onto_a_single_row_side_is_one_row() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE users (principal text PRIMARY KEY, disabled_at timestamptz);
             CREATE TABLE memberships (
                org_id uuid NOT NULL,
                principal text NOT NULL,
                PRIMARY KEY (org_id, principal)
             );
             CREATE FUNCTION principal_of(p text) RETURNS text STABLE LANGUAGE sql
                AS $$ SELECT p $$;",
        )
        .unwrap();
        // A one-row side and a table whose key its columns pin: the join
        // matches at most one row of the table per row of that side.
        for sql in [
            "SELECT u.disabled_at FROM (SELECT $1::text AS p) q \
             JOIN users u ON u.principal = q.p",
            "SELECT u.disabled_at FROM (SELECT $1::text AS p) q \
             LEFT JOIN users u ON u.principal = q.p",
            // The fact written in WHERE, over a comma join.
            "SELECT u.disabled_at FROM (SELECT $1::text AS p) q, users u \
             WHERE u.principal = q.p",
            // A call of the one-row side's column.
            "SELECT u.disabled_at FROM (SELECT $1::text AS p) q \
             JOIN users u ON u.principal = principal_of(q.p)",
            // A RIGHT join whose preserved side is the one-row subquery: the
            // pinned table is the nullable side.
            "SELECT q.p FROM users u RIGHT JOIN (SELECT $1::text AS p) q \
             ON u.principal = q.p",
        ] {
            assert!(select_one(&db, sql), "{sql}");
        }
        // One column of a composite key, a side that may have many rows, a
        // non-unique column, a FULL join and a set-returning function on the
        // one-row side all keep the proof away.
        for sql in [
            "SELECT m.principal FROM (SELECT $1::text AS p) q \
             JOIN memberships m ON m.principal = q.p",
            "SELECT u.disabled_at FROM (SELECT principal AS p FROM users) q \
             JOIN users u ON u.principal = q.p",
            "SELECT u.disabled_at FROM (SELECT $1::timestamptz AS p) q \
             JOIN users u ON u.disabled_at = q.p",
            "SELECT u.disabled_at FROM (SELECT $1::text AS p) q \
             FULL JOIN users u ON u.principal = q.p",
            "SELECT u.disabled_at FROM (SELECT unnest(ARRAY[$1::text]) AS p) q \
             JOIN users u ON u.principal = q.p",
            // The preserved (right) side is the many-row table: each of its
            // rows is emitted.
            "SELECT u.disabled_at FROM (SELECT $1::text AS p) q \
             RIGHT JOIN users u ON u.principal = q.p",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn aggregates_without_group_by_are_one_row() {
        let db = catalog();
        assert!(select_one(&db, "SELECT count(*) FROM users"));
        assert!(select_one(&db, "SELECT 1 FROM users HAVING count(*) > 0"));
        assert!(select_one(&db, "SELECT 1 FROM users ORDER BY max(id)"));
        // A plain column query over an aggregate's input is not.
        assert!(!select_one(&db, "SELECT id FROM users"));
        assert!(!select_one(
            &db,
            "SELECT id, count(*) FROM users GROUP BY id"
        ));
    }

    #[test]
    fn an_aggregate_over_a_from_subquery_is_one_row() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE a (id bigint PRIMARY KEY, due timestamptz);
             CREATE TABLE b (id bigint PRIMARY KEY, due timestamptz);",
        )
        .unwrap();
        // A top-level level has no other level an aggregate written in it
        // could belong to, whatever its arguments read.
        assert!(statement_one(
            &db,
            "SELECT min(due) AS soonest FROM (SELECT due FROM a) q"
        ));
        assert!(statement_one(
            &db,
            "SELECT min(due) AS soonest FROM \
             (SELECT due FROM a UNION ALL SELECT due FROM b) q"
        ));
        assert!(statement_one(&db, "SELECT min(due) AS soonest FROM a"));
        // A top-level CTE body is judged the same way.
        assert!(statement_one(
            &db,
            "WITH c AS (SELECT min(due) AS soonest FROM (SELECT due FROM a) q) \
             SELECT soonest FROM c"
        ));
        // A top-level set-operation branch too.
        let union = view(
            &db,
            "SELECT min(due) AS x FROM (SELECT due FROM a) q \
             UNION ALL SELECT now()",
        );
        let arm = top(&union).larg.as_deref().expect("left arm");
        assert!(select_at_most_one_row(&db, &union, arm));
        // A nested level's aggregate over an outer column stays the outer
        // level's: the inner select returns a row per `b` row, not one.
        let outer = view(
            &db,
            "SELECT (SELECT min(o.id) FROM (SELECT due FROM b) s) FROM a o",
        );
        let aggregate = outer
            .tree
            .nodes()
            .find_map(|(node, _)| match node {
                NodeRef::SelectStmt(select)
                    if select.target_list.iter().any(|target| {
                        matches!(target, Some(Node::ResTarget(target))
                            if matches!(target.val.as_ref(),
                                Some(Node::FuncCall(call))
                                    if string_list(&call.funcname) == ["min"]))
                    }) =>
                {
                    Some(select)
                }
                _ => None,
            })
            .expect("aggregate select");
        assert!(!select_at_most_one_row(&db, &outer, aggregate));
        // The same at a nested level with a FROM subquery: the argument
        // resolves against the subquery's output, so the aggregate is this
        // level's and the inner select is one row.
        let nested = view(
            &db,
            "SELECT (SELECT min(s.due) FROM (SELECT due FROM a) s) FROM b o",
        );
        let aggregate = nested
            .tree
            .nodes()
            .find_map(|(node, _)| match node {
                NodeRef::SelectStmt(select)
                    if select.target_list.iter().any(|target| {
                        matches!(target, Some(Node::ResTarget(target))
                            if matches!(target.val.as_ref(),
                                Some(Node::FuncCall(call))
                                    if string_list(&call.funcname) == ["min"]))
                    }) =>
                {
                    Some(select)
                }
                _ => None,
            })
            .expect("aggregate select");
        assert!(select_at_most_one_row(&db, &nested, aggregate));
    }

    #[test]
    fn a_nested_ctes_aggregate_may_belong_to_the_level_around_it() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE u (id integer);
             CREATE TABLE v (id integer);
             CREATE TABLE keyed (id integer PRIMARY KEY);",
        )
        .unwrap();
        // The issue's repro: `count(u.id)` is the *outer* level's
        // aggregate, so `c` has one row per `v` row and the ARRAY subquery
        // has more than one.
        let repro = view(
            &db,
            "SELECT ARRAY(WITH c AS (SELECT count(u.id) AS n FROM v) \
             SELECT n FROM c) FROM u",
        );
        assert!(!select_at_most_one_row(
            &db,
            &repro,
            array_select(top(&repro))
        ));
        // The same aggregate written only in the CTE body's ORDER BY.
        let ordered = view(
            &db,
            "SELECT ARRAY(WITH c AS (SELECT v.id FROM v ORDER BY count(u.id)) \
             SELECT 1 FROM c) FROM u",
        );
        assert!(!select_at_most_one_row(
            &db,
            &ordered,
            array_select(top(&ordered))
        ));
        // And one written only in a window function's FILTER.
        let filtered = view(
            &db,
            "SELECT ARRAY(WITH c AS (SELECT v.id, \
                sum(v.id) FILTER (WHERE count(u.id) > 0) OVER () AS s FROM v) \
             SELECT 1 FROM c) FROM u",
        );
        assert!(!select_at_most_one_row(
            &db,
            &filtered,
            array_select(top(&filtered))
        ));
        // An aggregate over the nested body's own FROM is still its own.
        let own = view(
            &db,
            "SELECT ARRAY(WITH c AS (SELECT count(v.id) AS n FROM v) \
             SELECT n FROM c) FROM u",
        );
        assert!(select_at_most_one_row(&db, &own, array_select(top(&own))));
        // A top-level CTE's aggregate still collapses its body to one row.
        assert!(statement_one(
            &db,
            "WITH c AS (SELECT count(v.id) AS n FROM v) SELECT n FROM c"
        ));
        assert!(statement_one(
            &db,
            "WITH c AS (SELECT min(id) AS n FROM keyed) SELECT n FROM c"
        ));
    }

    #[test]
    fn a_from_subquery_proven_one_row_is_one_relation() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql("CREATE TABLE a (id bigint PRIMARY KEY, x int);")
            .unwrap();
        // A single-row VALUES list, named by its alias column list.
        assert!(select_one(&db, "SELECT v FROM (VALUES (1)) AS one(v)"));
        // An aggregate over a table, named by the target alias.
        assert!(select_one(
            &db,
            "SELECT s.m FROM (SELECT min(x) AS m FROM a) s"
        ));
        // A key lookup the subquery bounds, with no LATERAL.
        assert!(select_one(
            &db,
            "SELECT s.x FROM (SELECT x FROM a WHERE id = $1) s"
        ));
        // A single-row CTE-less derived table in a join.
        assert!(select_one(
            &db,
            "SELECT a.id FROM a JOIN (SELECT 1 AS x) s ON s.x = a.x WHERE a.id = $1"
        ));
        // More than one VALUES row, a keyless subquery, and a subquery whose
        // target names aren't certain (so a reference can't bind to it) stay
        // unproven.
        assert!(!select_one(
            &db,
            "SELECT v FROM (VALUES (1), (2)) AS two(v)"
        ));
        assert!(!select_one(&db, "SELECT x FROM (SELECT x FROM a) s"));
        assert!(!select_one(
            &db,
            "SELECT s.id FROM (SELECT * FROM a) s WHERE s.id = $1"
        ));
    }

    #[test]
    fn a_from_subquery_with_its_own_with_uses_it() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql("CREATE TABLE a (id bigint PRIMARY KEY, x int);")
            .unwrap();
        // The review's repro: the subquery's own `c` (two rows) shadows the
        // outer one-row `c`. Proving the body against the outer environment
        // would read the outer CTE and call this one row.
        assert!(!select_one(
            &db,
            "WITH c(x) AS (VALUES (0)) \
             SELECT x FROM (WITH c(x) AS (VALUES (1), (2)) SELECT x FROM c) AS s"
        ));
        // Without the inner WITH the outer one-row CTE proves it, so the
        // shadowing case above is not a proof that always fails.
        assert!(select_one(
            &db,
            "WITH c(x) AS (VALUES (0)) SELECT x FROM (SELECT x FROM c) AS s"
        ));
        // An inner one-row `c` shadows the outer one just the same.
        assert!(select_one(
            &db,
            "WITH c(x) AS (VALUES (0)) \
             SELECT x FROM (WITH c(x) AS (VALUES (1)) SELECT x FROM c) AS s"
        ));
        // The SELECT an INSERT reads may carry its own WITH too, with the
        // same shadowing: the statement inserts two rows, not one.
        assert!(!statement_one(
            &db,
            "WITH c(x) AS (VALUES (0)) \
             INSERT INTO a (id) WITH c(x) AS (VALUES (1), (2)) SELECT x FROM c"
        ));
    }

    #[test]
    fn a_distinct_constant_projection_is_one_row() {
        let db = catalog();
        assert!(select_one(&db, "SELECT DISTINCT 1 AS present FROM users"));
        assert!(select_one(
            &db,
            "SELECT DISTINCT $1::text AS present FROM users"
        ));
        assert!(select_one(&db, "SELECT DISTINCT 1, 'x' FROM users"));
        assert!(select_one(&db, "SELECT DISTINCT 1 + 2 FROM users"));
        assert!(select_one(&db, "SELECT DISTINCT now() FROM users"));
        assert!(select_one(&db, "SELECT DISTINCT count(*) FROM users"));
        // A column can differ from row to row.
        assert!(!select_one(&db, "SELECT DISTINCT id FROM users"));
        assert!(!select_one(&db, "SELECT DISTINCT id + 1 FROM users"));
        // Volatile calls, window functions and set-returning calls.
        assert!(!select_one(&db, "SELECT DISTINCT random() FROM users"));
        assert!(!select_one(
            &db,
            "SELECT DISTINCT row_number() OVER () FROM users"
        ));
        assert!(!select_one(
            &db,
            "SELECT DISTINCT generate_series(1, 3) FROM users"
        ));
        // `DISTINCT ON` is not a plain `DISTINCT`.
        assert!(!select_one(&db, "SELECT DISTINCT ON (id) 1 FROM users"));
    }

    #[test]
    fn an_empty_grouping_set_is_one_row() {
        let db = catalog();
        assert!(select_one(&db, "SELECT count(*) FROM users GROUP BY ()"));
        assert!(select_one(&db, "SELECT 1 FROM users GROUP BY ()"));
        assert!(statement_one(&db, "SELECT count(*) FROM users GROUP BY ()"));
        // A repeated empty set is two groups.
        assert!(!select_one(
            &db,
            "SELECT count(*) FROM users GROUP BY GROUPING SETS ((), ())"
        ));
        // Any real grouping is a group per key.
        assert!(!select_one(&db, "SELECT count(*) FROM users GROUP BY id"));
        assert!(!select_one(&db, "SELECT 1 FROM users GROUP BY (), id"));
    }

    #[test]
    fn an_aggregate_argument_resolves_against_derived_tables() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE m (
                tenant_id bigint NOT NULL,
                user_id bigint NOT NULL,
                role text NOT NULL,
                PRIMARY KEY (tenant_id, user_id)
             );
             CREATE TABLE u (id bigint PRIMARY KEY);",
        )
        .unwrap();
        let aggregate_is_one_row = |sql: &str| {
            let view = view(&db, sql);
            let select = view
                .tree
                .nodes()
                .find_map(|(node, _)| match node {
                    NodeRef::SelectStmt(select)
                        if select.target_list.iter().any(|target| {
                            matches!(target, Some(Node::ResTarget(target))
                                if matches!(target.val.as_ref(),
                                    Some(Node::FuncCall(call))
                                        if string_list(&call.funcname) == ["count"]))
                        }) =>
                    {
                        Some(select)
                    }
                    _ => None,
                })
                .expect("count select");
            select_at_most_one_row(&db, &view, select)
        };
        // The issue's repro: `role` resolves to the FROM subquery's output,
        // so the aggregate belongs to this level and collapses it to one row.
        assert!(aggregate_is_one_row(
            "SELECT (SELECT count(DISTINCT role) FROM (SELECT role FROM m) s) FROM u"
        ));
        // A CTE reference's columns resolve the same way, through an alias
        // column list too.
        assert!(aggregate_is_one_row(
            "WITH c AS (SELECT role FROM m) \
             SELECT (SELECT count(c.role) FROM c) FROM u"
        ));
        assert!(aggregate_is_one_row(
            "WITH c(role_name) AS (SELECT role FROM m) \
             SELECT (SELECT count(c.role_name) FROM c) FROM u"
        ));
        // A reference to the outer level stays that level's aggregate: the
        // inner select then returns a row per `u` row.
        assert!(!aggregate_is_one_row(
            "SELECT (SELECT count(u.id) FROM (SELECT role FROM m) s) FROM u"
        ));
        // PG names `role || ''` `?column?` (FigureColname), so the
        // aggregate reads the subquery's column.
        assert!(aggregate_is_one_row(
            "SELECT (SELECT count(\"?column?\") FROM (SELECT role || '' FROM m) s) FROM u"
        ));
        // A subquery output name that isn't certain (PG names a scalar
        // sublink after the sublink's own target) refuses placement.
        assert!(!aggregate_is_one_row(
            "SELECT (SELECT count(role) FROM (SELECT (SELECT role) FROM m) s) FROM u"
        ));
    }

    #[test]
    fn a_cast_or_call_output_name_follows_figure_colname() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE src (v int);
             CREATE TABLE outer_rows (\"?column?\" int);",
        )
        .unwrap();
        let aggregate_is_one_row = |sql: &str| {
            let view = view(&db, sql);
            let select = view
                .tree
                .nodes()
                .find_map(|(node, _)| match node {
                    NodeRef::SelectStmt(select)
                        if select.target_list.iter().any(|target| {
                            matches!(target, Some(Node::ResTarget(target))
                                if matches!(target.val.as_ref(),
                                    Some(Node::FuncCall(call))
                                        if string_list(&call.funcname) == ["count"]))
                        }) =>
                    {
                        Some(select)
                    }
                    _ => None,
                })
                .expect("count select");
            select_at_most_one_row(&db, &view, select)
        };
        // The review's repro: PG names `v::int` `v`, so `"?column?"` is the
        // outer relation's column. The count is then the outer level's
        // aggregate and the inner select returns one row per `src` row.
        assert!(!aggregate_is_one_row(
            "WITH c AS (SELECT v::int FROM src) \
             SELECT ARRAY(SELECT count(\"?column?\") FROM c) FROM outer_rows"
        ));
        // PG names a function call's column after the function: `"lower"`
        // is the CTE's column, so the count is the inner level's aggregate
        // and collapses it to one row.
        assert!(aggregate_is_one_row(
            "WITH c AS (SELECT lower(v::text) FROM src) \
             SELECT ARRAY(SELECT count(\"lower\") FROM c) FROM outer_rows"
        ));
        // An explicit alias makes the name certain, so the same aggregate is
        // placed on this level and collapses it.
        assert!(aggregate_is_one_row(
            "WITH c(x) AS (SELECT v::int FROM src) \
             SELECT ARRAY(SELECT count(x) FROM c) FROM outer_rows"
        ));
        // An alias column list on the derived table does the same.
        assert!(aggregate_is_one_row(
            "SELECT ARRAY(SELECT count(x) \
              FROM (SELECT v::int FROM src) AS c(x)) FROM outer_rows"
        ));
    }

    #[test]
    fn a_set_operation_or_repeated_grouping_set_is_not_one_row() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql("CREATE TABLE keyed (id integer PRIMARY KEY);")
            .unwrap();
        // Each arm matches at most one row; the UNION ALL emits both.
        assert!(!statement_one(
            &db,
            "SELECT id FROM keyed WHERE id = $1 \
             UNION ALL SELECT id FROM keyed WHERE id = $1"
        ));
        // The empty grouping set written twice produces two groups.
        assert!(!statement_one(
            &db,
            "SELECT count(*) FROM keyed GROUP BY GROUPING SETS ((), ())"
        ));
        assert!(!select_one(
            &db,
            "SELECT count(*) FROM keyed GROUP BY GROUPING SETS ((), ())"
        ));
    }

    #[test]
    fn a_locked_join_of_determined_rows_is_one_row() {
        let db = catalog();
        assert!(statement_one(
            &db,
            "SELECT name FROM users WHERE id = $1 FOR UPDATE"
        ));
        // EvalPlanQual rechecks a locked row through each scan node, which
        // returns at most one tuple; the join doesn't multiply it.
        assert!(statement_one(
            &db,
            "SELECT u.name FROM users u JOIN orgs o ON o.id = u.org_id \
             WHERE u.id = $1 FOR UPDATE"
        ));
        assert!(statement_one(
            &db,
            "SELECT u.name FROM users u JOIN orgs o ON o.id = u.org_id \
             WHERE u.id = $1 FOR UPDATE OF u"
        ));
        assert!(statement_one(
            &db,
            "SELECT u.name FROM users u JOIN orgs o ON o.id = u.org_id \
             WHERE u.id = $1 FOR NO KEY UPDATE OF u SKIP LOCKED"
        ));
        assert!(statement_one(
            &db,
            "SELECT u.name FROM users u JOIN orgs o ON o.id = u.org_id \
             WHERE u.id = $1 FOR SHARE OF u NOWAIT"
        ));
        // The joined rows still have to be determined.
        assert!(!statement_one(
            &db,
            "SELECT u.name FROM users u JOIN orgs o ON o.id = u.org_id FOR UPDATE"
        ));
        assert!(!statement_one(
            &db,
            "SELECT c.id FROM customers c JOIN orders o ON o.customer_id = c.id \
             WHERE c.id = $1 FOR UPDATE"
        ));
    }

    #[test]
    fn a_cte_whose_columns_cant_all_be_listed_types_none_of_them() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE fdst (v float8);
             CREATE TABLE bids (id bigint PRIMARY KEY);",
        )
        .unwrap();
        // `n.*` names NEW under another alias: `k` must not take the type
        // of the column after it (two bigints can equal one float8).
        assert!(!statement_one(
            &db,
            "WITH r(k) AS (INSERT INTO fdst VALUES (9007199254740992) \
             RETURNING WITH (NEW AS n) n.*, 1 AS tail) \
             SELECT bids.id FROM r JOIN bids ON bids.id = r.k"
        ));
        assert!(!statement_one(
            &db,
            "WITH r(k) AS (INSERT INTO fdst VALUES (9007199254740992) RETURNING old.*, 1 AS tail) \
             SELECT bids.id FROM r JOIN bids ON bids.id = r.k"
        ));
    }

    #[test]
    fn select_without_from_is_one_row() {
        let db = catalog();
        assert!(select_one(&db, "SELECT 1"));
        assert!(select_one(&db, "SELECT now()"));
        assert!(select_one(&db, "VALUES (1)"));
        assert!(!select_one(&db, "VALUES (1), (2)"));
        // A set-returning call multiplies even with no FROM.
        assert!(!select_one(&db, "SELECT generate_series(1, 3)"));
        assert!(!select_one(
            &db,
            "SELECT count(*) FROM generate_series(1, 3)"
        ));
    }

    #[test]
    fn set_operations_are_not_one_row() {
        let db = catalog();
        assert!(!select_one(
            &db,
            "SELECT id FROM users UNION SELECT id FROM orgs"
        ));
        assert!(statement_one(
            &db,
            "SELECT id FROM users UNION SELECT id FROM orgs LIMIT 1"
        ));
    }

    #[test]
    fn a_partial_or_deferrable_unique_key_proves_nothing() {
        let db = catalog();
        assert!(!select_one(&db, "SELECT id FROM partials WHERE code = $1"));
        assert!(!select_one(
            &db,
            "SELECT code FROM deferred WHERE code = $1"
        ));
    }

    #[test]
    fn a_nonconjunctive_or_nonliteral_equality_proves_nothing() {
        let db = catalog();
        assert!(!select_one(&db, "SELECT id FROM users WHERE id IN (1, 2)"));
        assert!(!select_one(&db, "SELECT id FROM users WHERE id = ANY($1)"));
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE id = $1 OR id = $2"
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE id = org_id AND org_id = $1"
        ));
    }

    #[test]
    fn a_one_to_many_join_is_not_one_row() {
        let db = catalog();
        // The customer is determined; its orders are not.
        assert!(!select_one(
            &db,
            "SELECT o.id FROM customers c JOIN orders o ON o.customer_id = c.id WHERE c.id = $1"
        ));
    }

    #[test]
    fn relations_the_proof_cannot_see_through_are_not_one_row() {
        let db = catalog();
        for sql in [
            "SELECT id FROM nondeterministic WHERE code = $1",
            "SELECT id FROM parent WHERE id = $1",
            "SELECT id FROM v WHERE id = $1",
            "SELECT s.id FROM (SELECT id FROM users) s WHERE s.id = $1",
            "WITH c AS (SELECT id FROM users) SELECT id FROM c WHERE id = $1",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn statements_count_their_own_limits() {
        let db = catalog();
        for sql in [
            "SELECT id FROM users LIMIT 1",
            "SELECT id FROM users LIMIT 0",
            "SELECT id FROM users FETCH FIRST 1 ROWS ONLY",
            "SELECT id FROM users ORDER BY id LIMIT 1 OFFSET 10",
        ] {
            assert!(statement_one(&db, sql), "{sql}");
        }
        for sql in [
            "SELECT id FROM users LIMIT 2",
            "SELECT id FROM users ORDER BY id FETCH FIRST 2 ROWS ONLY",
            "SELECT id FROM users ORDER BY id FETCH FIRST 1 ROWS WITH TIES",
        ] {
            assert!(!statement_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn inserts_are_one_row_when_their_source_is() {
        let db = catalog();
        assert!(statement_one(
            &db,
            "INSERT INTO orgs (id, name) VALUES (1, 'a')"
        ));
        assert!(statement_one(
            &db,
            "INSERT INTO orgs (id, name) VALUES (1, 'a') ON CONFLICT DO NOTHING"
        ));
        assert!(!statement_one(
            &db,
            "INSERT INTO orgs (id, name) VALUES (1, 'a'), (2, 'b')"
        ));
        assert!(statement_one(
            &db,
            "INSERT INTO orgs (id, name) SELECT id, name FROM orgs WHERE id = $1"
        ));
        assert!(!statement_one(
            &db,
            "INSERT INTO orgs (id, name) SELECT id, name FROM orgs"
        ));
        // `DEFAULT VALUES` writes exactly one row.
        assert!(statement_one(&db, "INSERT INTO defaults DEFAULT VALUES"));
    }

    #[test]
    fn update_and_delete_count_a_determined_target() {
        let db = catalog();
        assert!(statement_one(
            &db,
            "UPDATE users SET name = 'x' WHERE id = $1"
        ));
        assert!(statement_one(&db, "DELETE FROM users WHERE email = $1"));
        assert!(!statement_one(&db, "UPDATE users SET name = 'x'"));
        assert!(!statement_one(
            &db,
            "UPDATE users SET name = 'x' WHERE org_id = $1"
        ));
        assert!(!statement_one(
            &db,
            "UPDATE users SET name = o.name FROM orgs o WHERE o.id = users.id"
        ));
        assert!(!statement_one(
            &db,
            "DELETE FROM users USING orgs o WHERE o.id = users.id"
        ));
    }

    #[test]
    fn a_with_clause_is_judged_by_its_main_statement() {
        let db = catalog();
        assert!(statement_one(
            &db,
            "WITH c AS (SELECT id FROM users) SELECT 1"
        ));
        assert!(statement_one(
            &db,
            "WITH c AS (SELECT id FROM users) SELECT id FROM orgs WHERE id = $1"
        ));
        assert!(!statement_one(
            &db,
            "WITH c AS (SELECT id FROM users) SELECT id FROM c"
        ));
    }

    #[test]
    fn merge_is_one_row_when_its_source_and_target_are_determined() {
        let db = catalog();
        // One source row, its key equality on the target's key: at most one
        // target row, so at most one action.
        assert!(statement_one(
            &db,
            "MERGE INTO orgs g USING (SELECT $1::bigint AS id) s ON g.id = s.id \
             WHEN MATCHED THEN UPDATE SET name = 'x' \
             WHEN NOT MATCHED THEN INSERT (id, name) VALUES (s.id, 'x') \
             RETURNING g.id",
        ));
        // A bare VALUES source, renamed by the alias column list.
        assert!(statement_one(
            &db,
            "MERGE INTO orgs g USING (VALUES ($1::bigint)) s(id) ON g.id = s.id \
             WHEN MATCHED THEN DELETE RETURNING g.id",
        ));
        // A single-row CTE source.
        assert!(statement_one(
            &db,
            "WITH s AS (SELECT $1::bigint AS id) \
             MERGE INTO orgs g USING s ON g.id = s.id \
             WHEN MATCHED THEN DELETE RETURNING g.id",
        ));
        // A subquery the proof bounds only by its constant LIMIT.
        assert!(statement_one(
            &db,
            "MERGE INTO orgs g USING (SELECT id FROM orgs ORDER BY id LIMIT 1) s \
             ON g.id = s.id WHEN MATCHED THEN DELETE RETURNING g.id",
        ));
    }

    #[test]
    fn merge_is_not_proved_without_one_source_row_and_a_target_key() {
        let db = catalog();
        // A base table source is not one row, even when the ON equates its
        // key to the target's.
        assert!(!statement_one(
            &db,
            "MERGE INTO orgs g USING owners s ON g.id = s.org_id \
             WHEN MATCHED THEN DELETE RETURNING g.id",
        ));
        // One source row, but no target key.
        assert!(!statement_one(
            &db,
            "MERGE INTO orgs g USING (SELECT $1::text AS name) s \
             ON g.name = s.name WHEN MATCHED THEN DELETE RETURNING g.id",
        ));
        // `WHEN NOT MATCHED BY SOURCE` acts on target rows the source
        // didn't match, so the source's row count bounds nothing.
        assert!(!statement_one(
            &db,
            "MERGE INTO orgs g USING (SELECT $1::bigint AS id) s ON g.id = s.id \
             WHEN NOT MATCHED BY SOURCE THEN DELETE RETURNING g.id",
        ));
        // A view target's rules can decide the returned rows.
        assert!(!statement_one(
            &db,
            "MERGE INTO v g USING (SELECT $1::bigint AS id) s ON g.id = s.id \
             WHEN MATCHED THEN DELETE RETURNING g.id",
        ));
    }

    #[test]
    fn a_single_row_cte_is_one_relation_with_no_key() {
        let db = catalog();
        // A data-modifying CTE: one bumped conversation row, inserted into
        // the event log.
        assert!(statement_one(
            &db,
            "WITH bump AS ( \
                 UPDATE conversations SET next_seq = next_seq + 1 WHERE id = $1 \
                 RETURNING next_seq - 1 AS seq, tenant_id \
             ) \
             INSERT INTO events (tenant_id, conversation_id, seq) \
             SELECT bump.tenant_id, $1, bump.seq FROM bump RETURNING seq",
        ));
        // A SELECT CTE with its own LIMIT counts the limit.
        assert!(statement_one(
            &db,
            "WITH candidate AS ( \
                 SELECT tenant_id, model_id FROM jobs \
                 WHERE state = 'queued' ORDER BY tenant_id FOR UPDATE SKIP LOCKED LIMIT 1 \
             ) \
             UPDATE jobs j SET state = 'running' FROM candidate c \
             WHERE j.tenant_id = c.tenant_id AND j.model_id = c.model_id \
             RETURNING j.tenant_id",
        ));
        // A CTE's columns are values a key equality may read.
        assert!(statement_one(
            &db,
            "WITH updated AS ( \
                 UPDATE things SET name = 'x' WHERE id = $1 RETURNING * \
             ) \
             SELECT updated.id, o.id FROM updated LEFT JOIN other o ON o.id = updated.other_id",
        ));
        // The same single-row CTE may be referenced twice.
        assert!(statement_one(
            &db,
            "WITH c AS (SELECT id FROM users WHERE id = $1) \
             SELECT a.id FROM c a JOIN c b ON b.id = a.id",
        ));
        // INSERT ... VALUES / INSERT ... SELECT CTEs with RETURNING.
        assert!(statement_one(
            &db,
            "WITH c AS (INSERT INTO orgs (id, name) VALUES (1, 'a') RETURNING id) \
             SELECT id FROM c WHERE id = $1",
        ));
        assert!(statement_one(
            &db,
            "WITH c AS ( \
                 INSERT INTO orgs (id, name) SELECT id, name FROM orgs WHERE id = $1 RETURNING id \
             ) \
             SELECT id FROM c",
        ));
    }

    #[test]
    fn a_cte_that_is_not_one_row_makes_the_proof_give_up() {
        let db = catalog();
        for sql in [
            // A multi-row body.
            "WITH c AS (SELECT id FROM users) SELECT id FROM c WHERE id = $1",
            // More than one VALUES row.
            "WITH c AS (INSERT INTO orgs (id, name) VALUES (1, 'a'), (2, 'b') RETURNING id) \
             SELECT id FROM c",
            // An UPDATE that isn't by key.
            "WITH c AS (UPDATE things SET name = 'x' RETURNING id) SELECT id FROM c",
            // A self-referencing WITH.
            "WITH RECURSIVE c AS ( \
                 SELECT 1 AS x UNION ALL SELECT x + 1 FROM c WHERE x < 5 \
             ) SELECT x FROM c WHERE x = 1",
        ] {
            assert!(!statement_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn a_recursive_cte_body_is_not_the_table_of_the_same_name() {
        let db = catalog();
        let view = view(
            &db,
            "WITH RECURSIVE users AS ( \
                 SELECT id FROM orgs \
                 UNION ALL \
                 SELECT id FROM users WHERE id = $1 \
             ) SELECT id FROM users WHERE id = $1",
        );
        let cte = top(&view)
            .with_clause
            .as_ref()
            .and_then(|with| with.ctes.first())
            .and_then(|node| match node {
                Some(Node::CommonTableExpr(cte)) => Some(cte),
                _ => None,
            })
            .unwrap();
        let Some(Node::SelectStmt(body)) = cte.ctequery.as_ref() else {
            panic!("not a set operation");
        };
        let term = body.rarg.as_deref().expect("recursive term");
        // The recursive term's `users` is the CTE, not the base table whose
        // primary key would otherwise prove the reference one row.
        assert!(!select_at_most_one_row(&db, &view, term));
    }

    #[test]
    fn update_from_and_delete_using_need_only_a_determined_target() {
        let db = catalog();
        assert!(statement_one(
            &db,
            "UPDATE users SET name = o.name FROM orgs o \
             WHERE users.id = $1 AND o.id = users.org_id",
        ));
        assert!(statement_one(
            &db,
            "DELETE FROM users USING orgs o \
             WHERE users.id = $1 AND o.id = users.org_id",
        ));
        // The target is determined even though the FROM / USING relation
        // matches many rows: the target row is written once.
        assert!(statement_one(
            &db,
            "UPDATE users SET name = 'x' FROM orgs o WHERE users.id = $1",
        ));
        assert!(statement_one(
            &db,
            "DELETE FROM users USING orgs o WHERE users.id = $1",
        ));
        // The target is not determined by an undetermined FROM relation.
        assert!(!statement_one(
            &db,
            "UPDATE users SET name = o.name FROM orgs o WHERE users.id = o.id",
        ));
        assert!(!statement_one(
            &db,
            "DELETE FROM users USING orgs o WHERE users.id = o.id",
        ));
    }

    #[test]
    fn an_opaque_from_item_does_not_abort_the_target_proof() {
        let db = catalog();
        // A set-returning function can't be modelled, but it doesn't have to
        // be: the target is determined on its own.
        assert!(statement_one(
            &db,
            "DELETE FROM users u USING unnest($2::bigint[]) AS permitted(id) \
             WHERE u.id = $1 AND u.id = permitted.id RETURNING u.id",
        ));
        assert!(statement_one(
            &db,
            "UPDATE users u SET name = 'x' FROM generate_series(1, 3) g \
             WHERE u.id = $1 RETURNING u.id",
        ));
        // A key equality that reads the opaque item proves nothing, so the
        // target isn't determined.
        assert!(!statement_one(
            &db,
            "DELETE FROM users u USING unnest($1::bigint[]) AS p(id) \
             WHERE u.id = p.id RETURNING u.id",
        ));
        // An unqualified name could be the opaque item's column.
        assert!(!statement_one(
            &db,
            "DELETE FROM users u USING unnest($1::bigint[]) AS p(k) \
             WHERE u.id = k RETURNING u.id",
        ));
    }

    #[test]
    fn dml_join_on_facts_determine_the_target() {
        let db = catalog();
        // `chosen` is one row; `t.id = chosen.tool_id` sits in the join's
        // `ON` and `c.id = t.id` in the `WHERE`, together completing the
        // target's key.
        assert!(statement_one(
            &db,
            "WITH chosen AS (SELECT tool_id FROM owners WHERE id = $1) \
             UPDATE cache c SET name = t.name \
             FROM chosen JOIN tools t ON t.id = chosen.tool_id \
             WHERE c.id = t.id RETURNING c.id",
        ));
        assert!(statement_one(
            &db,
            "WITH chosen AS (SELECT tool_id FROM owners WHERE id = $1) \
             DELETE FROM cache c \
             USING chosen JOIN tools t ON t.id = chosen.tool_id \
             WHERE c.id = t.id RETURNING c.id",
        ));
        // The chain doesn't reach the target's key.
        assert!(!statement_one(
            &db,
            "UPDATE cache c SET name = 'x' FROM tools t \
             WHERE c.name = t.name RETURNING c.id",
        ));
        // A LEFT JOIN's `ON` determines its nullable side (`o`), never the
        // preserved `t` the target's key would need.
        assert!(!statement_one(
            &db,
            "UPDATE cache c SET name = 'x' FROM tools t \
             LEFT JOIN owners o ON o.id = t.id \
             WHERE c.id = t.id RETURNING c.id",
        ));
        // The same join with a fact on the nullable side that determines
        // nothing leaves the target undetermined too.
        assert!(!statement_one(
            &db,
            "WITH chosen AS (SELECT tool_id FROM owners WHERE id = $1) \
             UPDATE cache c SET name = 'x' \
             FROM chosen LEFT JOIN tools t ON t.name = chosen.tool_id::text \
             WHERE c.id = t.id RETURNING c.id",
        ));
    }

    #[test]
    fn a_full_join_is_never_one_row_even_between_single_row_sides() {
        let db = catalog();
        assert!(!select_one(
            &db,
            "WITH a AS MATERIALIZED (SELECT 1 AS x), b AS MATERIALIZED (SELECT 2 AS y) \
             SELECT a.x, b.y FROM a FULL JOIN b ON a.x = b.y",
        ));
        // LEFT / RIGHT with the nullable side determined stay fine.
        assert!(select_one(
            &db,
            "WITH a AS MATERIALIZED (SELECT 1 AS x) \
             SELECT u.id FROM users u LEFT JOIN a ON a.x = u.id WHERE u.id = $1",
        ));
    }

    #[test]
    fn an_aggregate_over_outer_columns_is_the_outer_levels() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE u (id bigint PRIMARY KEY);
             CREATE TABLE v (id bigint PRIMARY KEY);",
        )
        .unwrap();
        // `count(u.id)` reads only the outer `u`, so the inner select is not
        // an aggregate query: it returns one row per `v` row.
        let check_inner = |sql: &str| {
            let view = view(&db, sql);
            let selects: Vec<&SelectStmt> = view
                .tree
                .nodes()
                .filter_map(|(node, _)| match node {
                    NodeRef::SelectStmt(select) => Some(select),
                    _ => None,
                })
                .collect();
            assert_eq!(selects.len(), 2, "{sql}");
            select_at_most_one_row(&db, &view, selects[1])
        };
        assert!(!check_inner(
            "SELECT (SELECT count(u.id) FROM v LIMIT 1) FROM u",
        ));
        // `count(*)` and an aggregate over the inner FROM are its own.
        assert!(check_inner(
            "SELECT (SELECT count(*) FROM v LIMIT 1) FROM u",
        ));
        assert!(check_inner("SELECT (SELECT count(v.id) FROM v) FROM u"));
    }

    #[test]
    fn a_partial_index_predicate_resolves_against_the_tables_real_names() {
        let db = catalog();
        // The alias renames attnum 2 (`active`) to `inactive` and attnum 3
        // (`inactive`) to `active`: the stored predicate's `active` is the
        // boolean column, not the query's `x.active` (an int).
        assert!(!select_one(
            &db,
            "SELECT x.k FROM alias_partial AS x(k, inactive, active) \
             WHERE x.k = 1 AND x.active",
        ));
        // `x.inactive` is the table's `active` boolean, so the predicate
        // holds.
        assert!(select_one(
            &db,
            "SELECT x.k FROM alias_partial AS x(k, inactive, active) \
             WHERE x.k = 1 AND x.inactive",
        ));
        assert!(select_one(
            &db,
            "SELECT k FROM alias_partial WHERE k = 1 AND active",
        ));
    }

    #[test]
    fn a_sublink_with_its_own_query_levels_is_not_a_fixed_value() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE u (id bigint PRIMARY KEY);
             CREATE TABLE v (id bigint PRIMARY KEY);",
        )
        .unwrap();
        // The CTE body's `id` binds to `u.id`, outside the sublink, not to
        // `v`; the old single-scope read took it as local.
        assert!(!select_one(
            &db,
            "SELECT u.id FROM u WHERE u.id = ( \
                 WITH c AS (SELECT id) \
                 SELECT v.id FROM v WHERE v.id = (SELECT id FROM c) LIMIT 1 \
             )",
        ));
        // A nested sublink can read the level being proven too.
        assert!(!select_one(
            &db,
            "SELECT u.id FROM u \
             WHERE u.id = (SELECT v.id FROM v WHERE v.id = (SELECT u.id))",
        ));
        // A plain uncorrelated scalar subquery still counts.
        assert!(select_one(
            &db,
            "SELECT u.id FROM u WHERE u.id = (SELECT v.id FROM v WHERE v.id = $1)",
        ));
    }

    #[test]
    fn a_returning_star_from_another_relation_has_unknown_columns() {
        let db = catalog();
        // `s.*` expands the FROM relation, not the target; its columns keep
        // the CTE single-row but carry no type, so `b.id` can't equate the
        // joined key.
        assert!(!statement_one(
            &db,
            "WITH r AS ( \
                 UPDATE dst d SET z = 1 FROM src s WHERE d.id = $1 RETURNING s.* \
             ) \
             SELECT b.id FROM r b JOIN other o ON o.id = b.id",
        ));
        // A bare `RETURNING *` with a FROM merges the FROM columns too, so
        // even a from relation with no columns leaves the star unknown.
        assert!(!statement_one(
            &db,
            "WITH r AS ( \
                 UPDATE dst SET z = 1 FROM src_empty WHERE dst.id = $1 RETURNING * \
             ) \
             SELECT b.id FROM r b JOIN other o ON o.id = b.id",
        ));
        // A target-qualified star is still the target's typed columns.
        assert!(statement_one(
            &db,
            "WITH r AS ( \
                 UPDATE dst d SET z = 1 FROM src s WHERE d.id = $1 RETURNING d.* \
             ) \
             SELECT b.id FROM r b JOIN other o ON o.id = b.id",
        ));
    }

    #[test]
    fn an_update_from_target_is_one_row_even_with_an_undetermined_source() {
        let db = catalog();
        assert!(statement_one(
            &db,
            "UPDATE dst SET z = 1 FROM src WHERE dst.id = $1 RETURNING dst.id",
        ));
        assert!(statement_one(
            &db,
            "DELETE FROM dst USING src WHERE dst.id = $1 RETURNING dst.id",
        ));
        assert!(!statement_one(
            &db,
            "UPDATE dst SET z = 1 FROM src WHERE dst.id = src.dst_id RETURNING dst.id",
        ));
        assert!(!statement_one(
            &db,
            "DELETE FROM dst USING src WHERE dst.id = src.dst_id RETURNING dst.id",
        ));
    }

    #[test]
    fn a_partial_unique_index_counts_when_its_predicate_holds() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT tool_call_id FROM tool_calls \
             WHERE conversation_id = $1 AND tool_call_id = $2 AND type = 'tool_result'",
        ));
        // Without the predicate's conjunct the index can't be used.
        assert!(!select_one(
            &db,
            "SELECT tool_call_id FROM tool_calls WHERE conversation_id = $1 AND tool_call_id = $2",
        ));
        assert!(!select_one(
            &db,
            "SELECT tool_call_id FROM tool_calls \
             WHERE conversation_id = $1 AND tool_call_id = $2 AND type = 'other'",
        ));
        // The predicate inside an OR isn't a fact at every row.
        assert!(!select_one(
            &db,
            "SELECT tool_call_id FROM tool_calls \
             WHERE conversation_id = $1 AND tool_call_id = $2 \
               AND (type = 'tool_result' OR type = 'other')",
        ));
    }

    #[test]
    fn an_in_or_any_partial_predicate_counts() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT code FROM any_codes WHERE code = $1 AND kind IN ('a', 'b')",
        ));
        assert!(select_one(
            &db,
            "SELECT code FROM any_codes \
             WHERE code = $1 AND kind = ANY (ARRAY['c', 'd'])",
        ));
        // A different list is not the predicate.
        assert!(!select_one(
            &db,
            "SELECT code FROM any_codes WHERE code = $1 AND kind IN ('a', 'c')",
        ));
    }

    #[test]
    fn a_bare_or_negated_boolean_partial_predicate_counts() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT code FROM flags WHERE code = $1 AND hidden",
        ));
        assert!(select_one(
            &db,
            "SELECT code FROM flags WHERE code = $1 AND NOT hidden",
        ));
    }

    #[test]
    fn a_strict_equality_implies_the_predicates_is_not_null() {
        let db = catalog();
        // `channel_id = $1` and `key = $3` are strict: a row they select has
        // neither column NULL, which is what the index's predicate asks.
        assert!(select_one(
            &db,
            "SELECT channel_id FROM lanes \
             WHERE channel_id = $1 AND identity_id = $2 AND key = $3 AND archived_at IS NULL",
        ));
        // The archived-at conjunct has to be written: nothing implies it.
        assert!(!select_one(
            &db,
            "SELECT channel_id FROM lanes \
             WHERE channel_id = $1 AND identity_id = $2 AND key = $3",
        ));
    }

    #[test]
    fn volatile_calls_outside_a_key_equality_do_not_block() {
        let db = catalog();
        // A target-list clock read and a cast to a user enum, over the
        // single-row bump CTE; its SET, RETURNING and the INSERT's RETURNING
        // are volatile too.
        assert!(statement_one(
            &db,
            "WITH bump AS ( \
                 UPDATE conversations \
                 SET next_seq = next_seq + 1, updated_at = clock_timestamp() WHERE id = $1 \
                 RETURNING next_seq - 1 AS seq, tenant_id \
             ) \
             INSERT INTO events (tenant_id, conversation_id, seq, created_at) \
             SELECT bump.tenant_id, $1, bump.seq, clock_timestamp() FROM bump \
             RETURNING clock_timestamp()",
        ));
        assert!(statement_one(
            &db,
            "WITH bump AS ( \
                 UPDATE conversations SET next_seq = next_seq + 1 WHERE id = $1 \
                 RETURNING next_seq - 1 AS seq, tenant_id \
             ) \
             INSERT INTO events (tenant_id, conversation_id, seq, type) \
             SELECT bump.tenant_id, $1, bump.seq, 'user_message'::conversation_event_type \
             FROM bump RETURNING seq",
        ));
        // Other WHERE conjuncts, the target list and ORDER BY.
        assert!(select_one(
            &db,
            "SELECT id FROM users WHERE id = $1 AND random() < 0.5"
        ));
        assert!(select_one(&db, "SELECT random() FROM users WHERE id = $1"));
        assert!(select_one(
            &db,
            "SELECT id FROM users WHERE id = $1 ORDER BY random()"
        ));
        // A volatile value operand decides which rows match: not provable.
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE id = (random() * 10)::int"
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE id = (random() * 10)::bigint"
        ));
    }

    #[test]
    fn a_volatile_cast_on_the_value_is_not_a_key_equality() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE keyed (id bigint PRIMARY KEY);
             CREATE TABLE spectral (id bigint PRIMARY KEY, v text NOT NULL);
             CREATE FUNCTION flaky(text) RETURNS bigint
                LANGUAGE sql VOLATILE AS 'SELECT length($1)::bigint';
             CREATE CAST (text AS bigint) WITH FUNCTION flaky(text) AS IMPLICIT;",
        )
        .unwrap();
        // The value is re-cast per candidate row, so several rows may match
        // the (unique) key even though the other side is determined.
        assert!(!select_one(
            &db,
            "SELECT k.id FROM keyed k JOIN spectral s ON k.id = s.v WHERE s.id = $1",
        ));

        // A cast that can't change its value per row keeps the proof.
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE keyed (id bigint PRIMARY KEY);
             CREATE TABLE spectral (id bigint PRIMARY KEY, v text NOT NULL);
             CREATE FUNCTION steady(text) RETURNS bigint
                LANGUAGE sql IMMUTABLE AS 'SELECT length($1)::bigint';
             CREATE CAST (text AS bigint) WITH FUNCTION steady(text) AS IMPLICIT;",
        )
        .unwrap();
        assert!(select_one(
            &db,
            "SELECT k.id FROM keyed k JOIN spectral s ON k.id = s.v WHERE s.id = $1",
        ));
    }

    #[test]
    fn an_uncorrelated_scalar_sublink_is_a_value() {
        let db = catalog();
        // A row locked by an uncorrelated scalar subquery.
        assert!(statement_one(
            &db,
            "UPDATE things SET name = 'x' \
             WHERE id = (SELECT id FROM things WHERE name = 'pending' \
                         ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1) \
             RETURNING id",
        ));
        // One half of a composite key read from another table.
        assert!(select_one(
            &db,
            "SELECT m.id FROM memory m \
             WHERE m.tenant_id = $1 \
               AND m.user_id = (SELECT user_id FROM conversations WHERE id = $2)",
        ));
        // A volatile call inside the still uncorrelated subquery is fine.
        assert!(select_one(
            &db,
            "SELECT id FROM users WHERE id = (SELECT id FROM users WHERE random() < 0.5)",
        ));
        // A subquery reading this level decides its value per row.
        assert!(!select_one(
            &db,
            "SELECT id FROM users u \
             WHERE id = (SELECT id FROM users WHERE id = u.id)",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM users u \
             WHERE id = (SELECT o.id FROM other o WHERE o.note = u.name)",
        ));
        // A target that isn't a bare column is not typed here.
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE id = (SELECT id + 1 FROM users LIMIT 1)",
        ));
        // A non-scalar sublink yields many values.
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE id IN (SELECT id FROM users)",
        ));
    }

    #[test]
    fn a_non_set_returning_function_in_from_is_one_row() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT true AS taken FROM pg_advisory_xact_lock($1::bigint)",
        ));
        assert!(select_one(&db, "SELECT 1 FROM abs(1)"));
        assert!(select_one(
            &db,
            "SELECT 1 FROM abs(-1) WITH ORDINALITY AS t(n, ord)",
        ));
        assert!(select_one(
            &db,
            "SELECT 1 FROM ROWS FROM (abs(1), length('a'))"
        ));
        // A function returning a set multiplies rows.
        assert!(!select_one(&db, "SELECT 1 FROM generate_series(1, 3)"));
        assert!(!select_one(&db, "SELECT 1 FROM unnest(ARRAY[1, 2])"));
        assert!(!select_one(
            &db,
            "SELECT 1 FROM ROWS FROM (abs(1), generate_series(1, 2))",
        ));
        // A determined table joined to the one-row function stays one row.
        assert!(select_one(
            &db,
            "SELECT u.id FROM users u JOIN pg_advisory_xact_lock($1::bigint) l ON true \
             WHERE u.id = $2",
        ));
    }

    #[test]
    fn a_not_in_or_not_all_partial_predicate_counts() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT conversation_id FROM not_in_codes \
             WHERE conversation_id = $1 AND state NOT IN ('finished', 'abandoned')",
        ));
        assert!(select_one(
            &db,
            "SELECT conversation_id FROM not_in_all_codes \
             WHERE conversation_id = $1 AND state <> ALL (ARRAY['finished', 'abandoned'])",
        ));
        // A different list is not the predicate.
        assert!(!select_one(
            &db,
            "SELECT conversation_id FROM not_in_codes \
             WHERE conversation_id = $1 AND state NOT IN ('finished', 'other')",
        ));
        assert!(!select_one(
            &db,
            "SELECT conversation_id FROM not_in_all_codes \
             WHERE conversation_id = $1 AND state <> ALL (ARRAY['finished', 'other'])",
        ));
    }

    #[test]
    fn redundant_distinct_spans_are_the_keywords_to_delete() {
        let db = catalog();
        let q = view(&db, "SELECT DISTINCT id FROM users");
        let spans = redundant_distinct_spans(&db, &q);
        assert_eq!(spans.len(), 1);
        assert_eq!(&q.sql[spans[0].clone()], "DISTINCT ");
        assert!(
            redundant_distinct_spans(&db, &view(&db, "SELECT DISTINCT name FROM users")).is_empty()
        );
    }

    #[test]
    fn a_data_modifying_statement_on_a_rewritten_relation_is_not_one_row() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE destination (id integer);
             CREATE VIEW incoming AS SELECT id FROM destination;
             CREATE RULE incoming_insert AS ON INSERT TO incoming
                DO INSTEAD INSERT INTO destination
                    SELECT n FROM generate_series(1, 2) AS g(n) RETURNING id;
             CREATE TABLE ruled (id integer PRIMARY KEY);
             CREATE RULE ruled_noop AS ON UPDATE TO ruled DO INSTEAD NOTHING;
             CREATE TABLE ruled_parent (id integer PRIMARY KEY);
             CREATE RULE ruled_parent_noop AS ON DELETE TO ruled_parent DO INSTEAD NOTHING;
             CREATE VIEW auto_updatable AS SELECT id FROM ruled_parent;",
        )
        .unwrap();
        // The issue's repro: the view's INSTEAD rule inserts two rows.
        assert!(!statement_one(
            &db,
            "INSERT INTO incoming VALUES (99) RETURNING id"
        ));
        // An auto-updatable view over a table with a rule is refused too.
        assert!(!statement_one(
            &db,
            "DELETE FROM auto_updatable WHERE id = 1"
        ));
        // A table with a rule of its own: its `RETURNING` is the rule's.
        assert!(!statement_one(&db, "UPDATE ruled SET id = 2 WHERE id = 1"));
        assert!(!statement_one(&db, "DELETE FROM ruled_parent WHERE id = 1"));
        // Without rules the same statements stay proven.
        assert!(statement_one(
            &db,
            "INSERT INTO destination VALUES (99) RETURNING id"
        ));
    }

    #[test]
    fn insert_default_values_is_one_row() {
        let db = catalog();
        assert!(statement_one(
            &db,
            "INSERT INTO defaults DEFAULT VALUES RETURNING id"
        ));
        assert!(statement_one(
            &db,
            "INSERT INTO defaults DEFAULT VALUES ON CONFLICT DO NOTHING RETURNING id"
        ));
    }

    #[test]
    fn do_nothing_never_proves_a_multirow_values_insert() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE dup_keys (id integer PRIMARY KEY, v text);
             CREATE TABLE dup_nulls (k integer UNIQUE, v text);
             CREATE TABLE dup_partial (k integer, v text);
             CREATE UNIQUE INDEX ON dup_partial (k) WHERE v IS NOT NULL;
             CREATE TABLE dup_trigger (k integer PRIMARY KEY);
             CREATE TABLE dup_infer (id integer PRIMARY KEY, v text UNIQUE);
             CREATE TABLE dup_identity (
                id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v text
             );
             CREATE TABLE dup_cast (k text PRIMARY KEY, v text);
             CREATE TABLE dup_volatile (id integer PRIMARY KEY, v text);
             CREATE FUNCTION dup_bump() RETURNS trigger LANGUAGE plpgsql
                AS $$ BEGIN NEW.k := NEW.k + 1; RETURN NEW; END $$;
             CREATE TRIGGER dup_before BEFORE INSERT ON dup_trigger
                FOR EACH ROW EXECUTE FUNCTION dup_bump();
             CREATE FUNCTION dup_cast_fn(integer) RETURNS text LANGUAGE sql VOLATILE
                AS $$ SELECT $1::text || random()::text $$;
             CREATE CAST (integer AS text)
                WITH FUNCTION dup_cast_fn(integer) AS ASSIGNMENT;
             CREATE FUNCTION dup_wipe() RETURNS text LANGUAGE plpgsql VOLATILE
                AS $$ BEGIN DELETE FROM dup_volatile; RETURN 'x'; END $$;",
        )
        .unwrap();
        // A duplicate key may make `DO NOTHING` skip the later row, but the
        // statement still writes one row per `VALUES` row: an identity the
        // `OVERRIDING USER VALUE` clause replaces, an assignment cast's
        // function may map equal literals to different keys, a volatile
        // non-key expression may delete the earlier row before the later
        // row's uniqueness check (its `RETURNING` row is already counted),
        // and any other key shape may simply not conflict. None of these is
        // proven one row.
        for sql in [
            // Every row gives the primary key the same literal.
            "INSERT INTO dup_keys (id, v) VALUES (1, 'a'), (1, 'b') \
             ON CONFLICT DO NOTHING RETURNING id",
            "INSERT INTO dup_keys (id, v) VALUES (1, 'a'), (1, 'b') \
             ON CONFLICT (id) DO NOTHING RETURNING id",
            // Different keys: both rows insert.
            "INSERT INTO dup_keys (id, v) VALUES (1, 'a'), (2, 'b') \
             ON CONFLICT DO NOTHING RETURNING id",
            // Only the non-key column is equal.
            "INSERT INTO dup_keys (id, v) VALUES (1, 'a'), (2, 'a') \
             ON CONFLICT DO NOTHING RETURNING id",
            // `DO UPDATE` returns the rows that conflicted too.
            "INSERT INTO dup_keys (id, v) VALUES (1, 'a'), (1, 'b') \
             ON CONFLICT (id) DO UPDATE SET v = excluded.v RETURNING id",
            // NULLs never conflict under a unique index.
            "INSERT INTO dup_nulls (k, v) VALUES (NULL, 'a'), (NULL, 'b') \
             ON CONFLICT DO NOTHING RETURNING k",
            // (A deferrable key can't arbitrate `DO NOTHING`: the executor
            // refuses it, so such a statement never runs.)
            // A partial index does not cover both rows.
            "INSERT INTO dup_partial (k, v) VALUES (1, 'a'), (1, 'b') \
             ON CONFLICT DO NOTHING RETURNING k",
            // A BEFORE INSERT trigger may rewrite the key.
            "INSERT INTO dup_trigger (k) VALUES (1), (1) \
             ON CONFLICT DO NOTHING RETURNING k",
            // A parameter is not a literal the parser fixes once.
            "INSERT INTO dup_keys (id, v) VALUES ($1, 'a'), ($1, 'b') \
             ON CONFLICT DO NOTHING RETURNING id",
            // The infer list must name the key's columns.
            "INSERT INTO dup_infer (id, v) VALUES (1, 'a'), (1, 'b') \
             ON CONFLICT (v) DO NOTHING RETURNING id",
            // The identity generates a different key for the second row.
            "INSERT INTO dup_identity (id, v) OVERRIDING USER VALUE \
             VALUES (1, 'a'), (1, 'b') ON CONFLICT DO NOTHING RETURNING id",
            // The assignment cast can turn both literals into different keys.
            "INSERT INTO dup_cast (k, v) VALUES (1, 'a'), (1, 'b') \
             ON CONFLICT DO NOTHING RETURNING k",
            // A volatile non-key call removes the earlier row first.
            "INSERT INTO dup_volatile (id, v) VALUES (1, 'a'), (1, dup_wipe()) \
             ON CONFLICT DO NOTHING RETURNING id",
        ] {
            assert!(!statement_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn partitioned_only_and_row_security_relations_are_one_row() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE part (id int PRIMARY KEY, v int) PARTITION BY RANGE (id);
             CREATE TABLE part_a PARTITION OF part FOR VALUES FROM (0) TO (10);
             CREATE TABLE parent (id int PRIMARY KEY);
             CREATE TABLE child () INHERITS (parent);
             CREATE TABLE secured (id int PRIMARY KEY);
             ALTER TABLE secured ENABLE ROW LEVEL SECURITY;",
        )
        .unwrap();
        // A partitioned table's parent key is global: PG requires the
        // partition key in it.
        assert!(select_one(&db, "SELECT v FROM part WHERE id = $1"));
        assert!(select_one(&db, "SELECT v FROM part_a WHERE id = $1"));
        // ONLY reads the parent row alone, whose key is unique there.
        assert!(select_one(&db, "SELECT id FROM ONLY parent WHERE id = $1"));
        // A plain reference reads the children too, whose keys may repeat.
        assert!(!select_one(&db, "SELECT id FROM parent WHERE id = $1"));
        // Row security only filters rows.
        assert!(select_one(&db, "SELECT id FROM secured WHERE id = $1"));
        // The same trust applies to a DML target.
        assert!(statement_one(
            &db,
            "UPDATE secured SET id = 2 WHERE id = 1 RETURNING id"
        ));
        assert!(statement_one(
            &db,
            "UPDATE part SET v = 1 WHERE id = $1 RETURNING id"
        ));
    }

    #[test]
    fn a_deterministic_custom_collation_key_is_one_row() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE COLLATION alias_c FROM \"C\";
             CREATE TABLE labels (label text COLLATE alias_c PRIMARY KEY);
             CREATE COLLATION ci_alias (
                provider = icu, locale = 'und-u-ks-level2', deterministic = false
             );
             CREATE TABLE ci_labels (label text COLLATE ci_alias PRIMARY KEY);",
        )
        .unwrap();
        assert!(select_one(&db, "SELECT label FROM labels WHERE label = $1"));
        assert!(select_one(
            &db,
            "SELECT label FROM labels WHERE label = 'x'"
        ));
        // A nondeterministic collation compares unequal strings as equal.
        assert!(!select_one(
            &db,
            "SELECT label FROM ci_labels WHERE label = $1"
        ));
    }

    #[test]
    fn a_nullable_side_is_fixed_only_once_its_preserved_side_is() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE nt (id int PRIMARY KEY);
             CREATE TABLE np (id int PRIMARY KEY);
             CREATE TABLE no (id text PRIMARY KEY);",
        )
        .unwrap();
        // `p` isn't determined, so some `p` rows match `o` and others
        // null-extend it: `quote_nullable(o.id)` is `'a'` on one and `NULL`
        // on another, and the target key matches two rows.
        assert!(!statement_one(
            &db,
            "DELETE FROM nt USING np LEFT JOIN no ON no.id = 'a' AND np.id = 1 \
             WHERE nt.id = length(quote_nullable(no.id)) RETURNING nt.id",
        ));
        // With the preserved side determined, the nullable side is one fixed
        // row (or none) on every output row.
        assert!(statement_one(
            &db,
            "DELETE FROM nt USING np LEFT JOIN no ON no.id = 'a' \
             WHERE np.id = 1 AND nt.id = length(quote_nullable(no.id)) RETURNING nt.id",
        ));
    }

    #[test]
    fn a_cast_keeps_its_inputs_collation_and_array_type() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE COLLATION ci_cast (
                provider = icu, locale = 'und-u-ks-level2', deterministic = false
             );
             CREATE TABLE ck (k text PRIMARY KEY);
             CREATE TABLE ak (id int PRIMARY KEY);
             CREATE FUNCTION eq_array(int, int[]) RETURNS boolean
                LANGUAGE sql IMMUTABLE STRICT AS 'SELECT true';
             CREATE OPERATOR public.= (LEFTARG = int, RIGHTARG = int[], FUNCTION = eq_array);",
        )
        .unwrap();
        // The cast to text keeps `ci_cast`, which wins over the key's
        // default collation: `'a'` matches both `'a'` and `'A'`.
        assert!(!statement_one(
            &db,
            "MERGE INTO ck USING (SELECT ('a'::text COLLATE ci_cast)::text AS k) s \
             ON ck.k = s.k WHEN MATCHED THEN DELETE RETURNING ck.k",
        ));
        // A cast to a type without collation compares bytewise.
        assert!(statement_one(
            &db,
            "MERGE INTO ak USING (SELECT '1'::int AS id) s \
             ON ak.id = s.id WHEN MATCHED THEN DELETE RETURNING ak.id",
        ));
        // `int[]` is an array: `ak.id = s.k` is the user's `(int, int[])`
        // operator, not the key's equality.
        assert!(!statement_one(
            &db,
            "MERGE INTO ak USING (SELECT ARRAY[1]::int[] AS k) s \
             ON ak.id = s.k WHEN MATCHED THEN DELETE RETURNING ak.id",
        ));
    }

    #[test]
    fn boolean_partial_index_predicates_follow_value_comparisons() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE qv (
                id bigint PRIMARY KEY, qid bigint NOT NULL, latest boolean NOT NULL
             );
             CREATE UNIQUE INDEX qv_latest ON qv (qid) WHERE latest;
             CREATE TABLE qv_hidden (
                id bigint PRIMARY KEY, qid bigint NOT NULL, hidden boolean NOT NULL
             );
             CREATE UNIQUE INDEX qv_hidden_key ON qv_hidden (qid) WHERE NOT hidden;",
        )
        .unwrap();
        for sql in [
            "SELECT id FROM qv WHERE qid = $1 AND latest",
            "SELECT id FROM qv WHERE qid = $1 AND latest = true",
            "SELECT id FROM qv WHERE qid = $1 AND true = latest",
            "SELECT id FROM qv WHERE qid = $1 AND latest IS TRUE",
        ] {
            assert!(select_one(&db, sql), "{sql}");
        }
        for sql in [
            "SELECT id FROM qv WHERE qid = $1",
            "SELECT id FROM qv WHERE qid = $1 AND latest = false",
            "SELECT id FROM qv WHERE qid = $1 AND latest IS NOT TRUE",
            "SELECT id FROM qv WHERE qid = $1 AND latest IS FALSE",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
        for sql in [
            "SELECT id FROM qv_hidden WHERE qid = $1 AND hidden = false",
            "SELECT id FROM qv_hidden WHERE qid = $1 AND false = hidden",
            "SELECT id FROM qv_hidden WHERE qid = $1 AND hidden IS FALSE",
            "SELECT id FROM qv_hidden WHERE qid = $1 AND NOT hidden",
        ] {
            assert!(select_one(&db, sql), "{sql}");
        }
        for sql in [
            "SELECT id FROM qv_hidden WHERE qid = $1 AND hidden = true",
            "SELECT id FROM qv_hidden WHERE qid = $1 AND hidden IS NOT FALSE",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
        // The statement proofs read the same conjuncts.
        assert!(statement_one(
            &db,
            "UPDATE qv SET latest = false \
             WHERE qid = $1 AND latest = true RETURNING id"
        ));
        assert!(statement_one(
            &db,
            "DELETE FROM qv WHERE qid = $1 AND latest IS TRUE RETURNING id"
        ));
        assert!(!statement_one(
            &db,
            "UPDATE qv SET latest = false WHERE qid = $1 RETURNING id"
        ));
    }

    #[test]
    fn a_singleton_table_is_one_row() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE single (
                singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
                v int
             );
             CREATE TABLE single_int (
                id int NOT NULL, v int, UNIQUE (id), CHECK (id = 7)
             );
             CREATE TABLE single_multi (
                a int NOT NULL, b int NOT NULL, PRIMARY KEY (a, b),
                CHECK (a = 1), CHECK (b = 2)
             );
             CREATE TABLE and_single (
                id int PRIMARY KEY, flag boolean NOT NULL, CHECK (flag AND id = 3)
             );
             CREATE TABLE noinherit_single (
                id int PRIMARY KEY, CONSTRAINT fixed CHECK (id = 1) NO INHERIT
             );
             CREATE TABLE no_check (id int PRIMARY KEY);
             CREATE TABLE nullable_single (id int UNIQUE, v int, CHECK (id = 1));
             CREATE TABLE other_check (
                id int PRIMARY KEY, flag boolean NOT NULL, CHECK (flag)
             );
             CREATE TABLE or_single (id int PRIMARY KEY, CHECK (id = 1 OR id = 2));
             CREATE TABLE not_valid (id int PRIMARY KEY);
             ALTER TABLE not_valid ADD CONSTRAINT nv CHECK (id = 1) NOT VALID;
             CREATE TABLE not_enforced (id int PRIMARY KEY);
             ALTER TABLE not_enforced ADD CONSTRAINT ne CHECK (id = 1) NOT ENFORCED;
             CREATE TABLE parent_single (id int PRIMARY KEY CHECK (id = 1));
             CREATE TABLE child_single () INHERITS (parent_single);",
        )
        .unwrap();
        for sql in [
            "SELECT v FROM single",
            "SELECT v FROM single WHERE v > 0",
            "SELECT v FROM single_int",
            "SELECT a, b FROM single_multi",
            "SELECT id FROM and_single",
            "SELECT id FROM noinherit_single",
        ] {
            assert!(select_one(&db, sql), "{sql}");
        }
        // The relation is determined with no WHERE fact, so the statement
        // writes at most one row too.
        assert!(statement_one(&db, "UPDATE single SET v = 1 RETURNING v"));
        assert!(statement_one(&db, "DELETE FROM single"));
        for sql in [
            "SELECT id FROM no_check",
            "SELECT v FROM nullable_single",
            "SELECT id FROM other_check",
            "SELECT id FROM or_single",
            "SELECT id FROM not_valid",
            "SELECT id FROM not_enforced",
            "SELECT id FROM parent_single",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn a_singleton_check_equality_needs_no_user_defined_operator() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql("CREATE TABLE plain (id int PRIMARY KEY CHECK (id = 1));")
            .unwrap();
        assert!(select_one(&db, "SELECT id FROM plain"));
        db.apply_sql(
            "CREATE SCHEMA loose;
             CREATE FUNCTION loose.eq(int, int) RETURNS boolean
                LANGUAGE sql IMMUTABLE AS $$ SELECT true $$;
             CREATE OPERATOR loose.=
                (LEFTARG = int, RIGHTARG = int, FUNCTION = loose.eq);",
        )
        .unwrap();
        // The review's repro: the CHECK's `=` was bound under a `search_path`
        // that had `loose.=` first, and it always returns true, so the column
        // isn't fixed at all. The stored expression only keeps the name `=`,
        // so re-resolving it under `pg_catalog, public` would find the
        // built-in equality and wrongly prove one row.
        db.apply_sql(
            "SET search_path = loose, pg_catalog, public;
             CREATE TABLE public.singleton (id int PRIMARY KEY CHECK (id = 1));
             SET search_path = pg_catalog, public;",
        )
        .unwrap();
        assert!(!select_one(&db, "SELECT id FROM public.singleton"));
        // A boolean CHECK involves no operator, so it stays trusted.
        db.apply_sql(
            "CREATE TABLE public.flagged (ok boolean PRIMARY KEY CHECK (ok));
             CREATE TABLE public.flagged_not (ok boolean PRIMARY KEY CHECK (NOT ok));",
        )
        .unwrap();
        assert!(select_one(&db, "SELECT ok FROM public.flagged"));
        assert!(select_one(&db, "SELECT ok FROM public.flagged_not"));
    }

    /// What the CHECK constraints leave a key column is read by the
    /// constraint engine: one value however it is written — a one-item
    /// `IN`, a range of one integer, two constraints that only meet at one
    /// value — and still nothing when two values are left.
    #[test]
    fn a_singleton_key_however_the_check_writes_it() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE one_in (k text PRIMARY KEY CHECK (k IN ('x')), v int);
             CREATE TABLE one_range (n int PRIMARY KEY CHECK (n BETWEEN 4 AND 4), v int);
             CREATE TABLE two_checks (
                n int PRIMARY KEY, v int, CHECK (n >= 1), CHECK (n <= 1)
             );
             CREATE TABLE two_left (n int PRIMARY KEY CHECK (n BETWEEN 1 AND 2), v int);",
        )
        .unwrap();
        for sql in [
            "SELECT v FROM one_in",
            "SELECT v FROM one_range",
            "SELECT v FROM two_checks",
        ] {
            assert!(select_one(&db, sql), "{sql}");
        }
        assert!(!select_one(&db, "SELECT v FROM two_left"));
    }

    #[test]
    fn an_invalid_parent_index_does_not_prove_one_row() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE p (id int) PARTITION BY RANGE (id);
             CREATE TABLE p0 PARTITION OF p FOR VALUES FROM (0) TO (10);
             CREATE UNIQUE INDEX p_id ON ONLY p (id);",
        )
        .unwrap();
        // The parent's `ON ONLY` index is invalid — it enforces nothing
        // until every partition has a matching index attached — so the key
        // lookup isn't proven.
        assert!(!select_one(&db, "SELECT id FROM p WHERE id = 1"));
        // Once every partition's index is attached, the parent index is
        // valid again and proves the lookup.
        db.apply_sql(
            "CREATE UNIQUE INDEX p0_id ON p0 (id);
             ALTER INDEX p_id ATTACH PARTITION p0_id;",
        )
        .unwrap();
        assert!(select_one(&db, "SELECT id FROM p WHERE id = 1"));
    }

    /// The first `SELECT` in `view` that carries a `LIMIT`.
    fn limited_select(view: &QueryView) -> &SelectStmt {
        view.tree
            .nodes()
            .find_map(|(node, _)| match node {
                NodeRef::SelectStmt(select) if select.limit_count.is_some() => Some(select),
                _ => None,
            })
            .expect("a limited select")
    }

    #[test]
    fn a_lateral_scope_sees_the_cte_items_to_its_left() {
        let db = catalog();
        // The issue's repro: the lateral subquery is keyed by the
        // single-row CTE's column, a value item of the level around it.
        let repro = "WITH o AS (SELECT id, tool_id FROM owners WHERE id = $1) \
             SELECT o.id, w.name FROM o \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t WHERE t.id = o.tool_id) w \
             ON true";
        assert!(select_one(&db, repro), "{repro}");
        assert!(statement_one(&db, repro), "{repro}");
        // The same with an unqualified column reference.
        assert!(select_one(
            &db,
            "WITH o AS (SELECT tool_id FROM owners WHERE id = $1) \
             SELECT o.tool_id, w.name FROM o \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t WHERE t.id = tool_id) w \
             ON true",
        ));
        // A data-modifying CTE's `RETURNING` columns are value items too.
        assert!(statement_one(
            &db,
            "WITH o AS ( \
                 UPDATE owners SET tool_id = tool_id WHERE id = $1 RETURNING id, tool_id \
             ) \
             SELECT o.id, w.name FROM o \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t WHERE t.id = o.tool_id) w \
             ON true",
        ));
        // A STABLE call of the CTE's column is one value per `o` row.
        assert!(select_one(
            &db,
            "WITH o AS (SELECT id, tool_id FROM owners WHERE id = $1) \
             SELECT o.id, w.name FROM o \
             LEFT JOIN LATERAL \
                (SELECT t.name FROM tools t WHERE t.id = stable_fn(o.tool_id)) w \
             ON true",
        ));
    }

    #[test]
    fn a_lateral_scope_sees_the_derived_items_to_its_left() {
        let db = catalog();
        // A FROM subquery's output columns are typed from its target list.
        assert!(select_one(
            &db,
            "SELECT o.id, w.name FROM (SELECT id, tool_id FROM owners WHERE id = $1) o \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t WHERE t.id = o.tool_id) w \
             ON true",
        ));
        // A single-row VALUES list's column, through the alias column list.
        assert!(select_one(
            &db,
            "SELECT v.i, w.name FROM (VALUES ($1::bigint)) v(i) \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t WHERE t.id = v.i) w \
             ON true",
        ));
        // A non-set-returning FROM function's output column.
        assert!(select_one(
            &db,
            "SELECT s.v, w.name FROM stable_fn($1) s(v) \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t WHERE t.id = s.v) w \
             ON true",
        ));
        // Two laterals: the second is keyed by the first's output column.
        assert!(select_one(
            &db,
            "WITH o AS (SELECT id, tool_id FROM owners WHERE id = $1) \
             SELECT o.id, y.name FROM o, LATERAL ( \
                 SELECT t.name, t.id FROM tools t WHERE t.id = o.tool_id \
             ) x LEFT JOIN LATERAL (SELECT g.name FROM orgs g WHERE g.id = x.id) y \
             ON true",
        ));
    }

    #[test]
    fn a_from_subquery_sees_no_item_of_its_own_level() {
        let db = catalog();
        // The inner `a.lookup` is the float8 one: two bigint keys compare
        // equal to the same float8 value, so each level of this query can
        // return two rows.
        let nested = "SELECT w.id FROM outer_rows a CROSS JOIN LATERAL ( \
             SELECT z.id FROM inner_rows a CROSS JOIN LATERAL ( \
                 SELECT k.id FROM keys k WHERE k.id = a.lookup \
             ) z WHERE a.id = 1 \
         ) w WHERE a.id = 1";
        assert!(!select_one(&db, nested), "{nested}");
        // A non-LATERAL FROM subquery can't see its level's `x`: the
        // reference binds to the outer level's float8 column, so the LIMIT
        // is not redundant.
        let shadowed = "SELECT ARRAY( \
             SELECT s.id FROM outer_rows x \
             CROSS JOIN (SELECT k.id FROM keys k WHERE k.id = x.lookup LIMIT 1) s \
             WHERE x.id = 1 \
         ) AS arr FROM inner_rows x WHERE x.id = 1";
        let view = view(&db, shadowed);
        assert!(
            !select_at_most_one_row(&db, &view, limited_select(&view)),
            "{shadowed}"
        );
    }

    #[test]
    fn from_subquery_and_values_columns_carry_their_types() {
        let db = catalog();
        // A single-row VALUES list feeding a composite key.
        assert!(select_one(
            &db,
            "SELECT p.v FROM pairs p \
             JOIN (VALUES ($1::bigint, $2::bigint)) k(a, b) ON p.a = k.a AND p.b = k.b",
        ));
        // A FROM subquery's typed output columns.
        assert!(select_one(
            &db,
            "SELECT p.v FROM pairs p, \
             (SELECT $1::bigint AS a, $2::bigint AS b) k \
             WHERE p.a = k.a AND p.b = k.b",
        ));
        assert!(select_one(
            &db,
            "SELECT t.id FROM (VALUES (1)) AS r(id) JOIN tools t ON t.id = r.id",
        ));
        // A VALUES column is typed only when every row's value has the same
        // known type: `1` and a float8 (which equal different bigints) are
        // not one type.
        let mixed = "WITH chosen(x) AS ( \
             VALUES (1), (9007199254740992::double precision) ORDER BY 1 DESC LIMIT 1 \
         ) SELECT k.id FROM chosen JOIN keys k ON k.id = chosen.x";
        assert!(!select_one(&db, mixed), "{mixed}");
        // A cast to a non-collatable type compares bytewise.
        assert!(select_one(
            &db,
            "WITH k AS (SELECT $1::bigint AS id) \
             SELECT u.email FROM users u JOIN k ON u.id = k.id",
        ));
    }

    #[test]
    fn an_unknown_cast_output_column_is_not_typed() {
        let mut db = catalog();
        // An implicit user cast can turn the `unknown` PG resolves to
        // `text` into anything: two bigint keys equal the same float8.
        db.apply_sql(
            "CREATE FUNCTION float_from_text(text) RETURNS float8 LANGUAGE sql IMMUTABLE
                AS $$ SELECT $1::numeric::float8 $$;
             CREATE CAST (text AS float8) WITH FUNCTION float_from_text(text) AS IMPLICIT;",
        )
        .unwrap();
        let sql = "SELECT k.id FROM (VALUES ('9007199254740992'::unknown)) v(x) \
                   JOIN keys k ON k.id = v.x";
        assert!(!select_one(&db, sql), "{sql}");
        // A plain string literal stays text, and an explicit bigint cast is
        // the exact key type: the lookup is one row.
        assert!(select_one(
            &db,
            "SELECT k.id FROM (VALUES ('9007199254740992'::bigint)) v(x) \
             JOIN keys k ON k.id = v.x",
        ));
    }

    #[test]
    fn a_composite_from_function_column_keeps_its_position() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TYPE pair AS (a int, b float8);
             CREATE FUNCTION make_pair() RETURNS pair LANGUAGE sql IMMUTABLE
                AS $$ SELECT ROW(0, 9007199254740992::float8)::pair $$;",
        )
        .unwrap();
        // `make_pair()` expands into two columns, so `f.b` is its float8:
        // two bigint keys equal it.
        let sql = "SELECT s.id FROM ROWS FROM (make_pair(), hashtextextended('', 0)) AS f(a, b, c) \
                   CROSS JOIN LATERAL (SELECT k.id FROM keys k WHERE k.id = f.b) s";
        assert!(!select_one(&db, sql), "{sql}");
    }

    #[test]
    fn an_unaliased_from_function_column_does_not_escape_a_level() {
        let mut db = catalog();
        db.apply_sql("CREATE TABLE o (ceil bigint PRIMARY KEY);")
            .unwrap();
        // The FROM function's column is named `ceil`; it must not resolve to
        // the outer table's bigint `o.ceil` — its float8 matches two keys.
        let sql = "SELECT w.id FROM o CROSS JOIN LATERAL ( \
                       SELECT z.id FROM ceil(9007199254740992::float8) \
                       CROSS JOIN LATERAL (SELECT k.id FROM keys k WHERE k.id = ceil) z \
                   ) w WHERE o.ceil = 0";
        assert!(!select_one(&db, sql), "{sql}");
    }

    #[test]
    fn a_collatable_from_function_column_is_not_typed() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE COLLATION ci_f (
                provider = icu, locale = 'und-u-ks-level2', deterministic = false
             );
             CREATE TABLE text_keys (id text PRIMARY KEY);",
        )
        .unwrap();
        // `repeat` is collatable, so its result can carry the argument's
        // nondeterministic collation: it isn't one key value.
        let sql = "SELECT s.id FROM repeat('a' COLLATE ci_f, 1) AS f(v) \
                   CROSS JOIN LATERAL (SELECT k.id FROM text_keys k WHERE k.id = f.v) s";
        assert!(!select_one(&db, sql), "{sql}");
    }

    #[test]
    fn a_non_collatable_scalar_from_function_column_is_typed() {
        let db = catalog();
        // The safe shape: one scalar function whose return type has no
        // collation, with an alias column list naming its only column.
        let sql = "SELECT w.name FROM stable_fn($1) s(v) \
                   LEFT JOIN LATERAL (SELECT t.name FROM tools t WHERE t.id = s.v) w ON true";
        assert!(select_one(&db, sql), "{sql}");
    }

    #[test]
    fn a_fixed_distinct_target_refuses_a_defaulted_call() {
        let db = catalog();
        // `pick()` leaves `x` to its default, `nextval('picks')`, which PG
        // evaluates per row: the targets differ, so DISTINCT keeps both.
        assert!(!select_one(&db, "SELECT DISTINCT pick() FROM inputs"));
        // Every parameter spelled is one value per evaluation.
        assert!(select_one(&db, "SELECT DISTINCT pick(1) FROM inputs"));
    }

    #[test]
    fn a_from_subquerys_limit_bounds_it_to_one_row() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE events (id bigint PRIMARY KEY);
             CREATE TABLE owners (id bigint PRIMARY KEY);
             CREATE TABLE tools (id bigint PRIMARY KEY, name text NOT NULL, owner_id bigint);",
        )
        .unwrap();
        assert!(select_one(
            &db,
            "SELECT latest.id FROM \
             (SELECT id FROM events ORDER BY id DESC LIMIT 1) latest",
        ));
        assert!(select_one(
            &db,
            "SELECT o.id, w.name FROM owners o \
             LEFT JOIN LATERAL \
                (SELECT t.name FROM tools t WHERE t.owner_id = o.id \
                 ORDER BY t.id LIMIT 1) w ON true \
             WHERE o.id = $1",
        ));
        assert!(select_one(
            &db,
            "SELECT o.id, w.name FROM owners o \
             LEFT JOIN LATERAL \
                (SELECT t.name FROM tools t WHERE t.owner_id = o.id \
                 ORDER BY t.id FETCH FIRST 1 ROW ONLY) w ON true \
             WHERE o.id = $1",
        ));
        for sql in [
            "SELECT latest.id FROM \
             (SELECT id FROM events ORDER BY id DESC FETCH FIRST 1 ROW WITH TIES) latest",
            "SELECT latest.id FROM (SELECT id FROM events ORDER BY id DESC LIMIT 2) latest",
            "SELECT latest.id FROM \
             (SELECT id FROM events WHERE id > $1 ORDER BY id DESC LIMIT $2) latest",
            "SELECT o.id, w.name FROM owners o \
             LEFT JOIN LATERAL (SELECT t.name FROM tools t ORDER BY t.id LIMIT 2) w ON true \
             WHERE o.id = $1",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
        // `redundant_limit` still sees the count before the limit: the
        // select's own LIMIT doesn't prove it redundant.
        assert!(!select_one(&db, "SELECT id FROM events LIMIT 1"));
        assert!(statement_one(&db, "SELECT id FROM events LIMIT 1"));
    }

    #[test]
    fn a_single_valued_group_key_is_one_group() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT o.id, count(t.id) FROM owners o \
             LEFT JOIN tools t ON t.owner_id = o.id \
             WHERE o.id = $1 GROUP BY o.id",
        ));
        assert!(select_one(
            &db,
            "SELECT o.org_id, count(*) FROM owners o \
             WHERE o.org_id = $1 GROUP BY o.org_id",
        ));
        assert!(select_one(
            &db,
            "SELECT o.id FROM owners o WHERE o.id = $1 GROUP BY o.id",
        ));
        assert!(select_one(
            &db,
            "SELECT DISTINCT ON (o.org_id) o.id FROM owners o \
             WHERE o.org_id = $1 ORDER BY o.org_id, o.id",
        ));
        // A bare name that is only the input column, or the output column
        // that is that same column.
        assert!(select_one(
            &db,
            "SELECT DISTINCT ON (org_id) o.id FROM owners o \
             WHERE o.org_id = $1 ORDER BY org_id, o.id",
        ));
        assert!(select_one(
            &db,
            "SELECT DISTINCT ON (org_id) org_id, o.id FROM owners o \
             WHERE o.org_id = $1 ORDER BY org_id, o.id",
        ));
        // `t.owner_id + 0` is named `?column?`: `org_id` is the input column.
        assert!(select_one(
            &db,
            "SELECT DISTINCT ON (org_id) t.owner_id + 0 FROM owners o \
             JOIN tools t ON t.owner_id = o.id WHERE o.org_id = $1",
        ));
        // A determined relation's column is one value even without a fact
        // about it.
        assert!(select_one(
            &db,
            "SELECT o.org_id, count(*) FROM owners o \
             WHERE o.id = $1 GROUP BY o.org_id",
        ));
        for sql in [
            "SELECT o.org_id, count(*) FROM owners o GROUP BY o.org_id",
            "SELECT count(*) FROM owners o GROUP BY ROLLUP (o.org_id)",
            "SELECT count(*) FROM owners o GROUP BY CUBE (o.org_id)",
            "SELECT count(*) FROM owners o GROUP BY DISTINCT o.org_id",
            // Only `owners` is determined; `tools` may have many rows.
            "SELECT count(t.id) FROM owners o \
             LEFT JOIN tools t ON t.owner_id = o.id \
             WHERE o.id = $1 GROUP BY t.name",
            // The nullable side's column isn't single-valued on the
            // null-extended rows, even when the join determines the side.
            "SELECT count(*) FROM owners o \
             LEFT JOIN tools t ON t.id = $1 GROUP BY t.name",
            // `DISTINCT ON (1)` is the first target, not the constant 1.
            "SELECT DISTINCT ON (1) o.id FROM owners o",
            // A bare `DISTINCT ON` name is the output column first: here
            // `t.owner_id`, not the input `org_id` the WHERE fixes.
            "SELECT DISTINCT ON (org_id) t.owner_id AS org_id FROM owners o \
             JOIN tools t ON t.owner_id = o.id WHERE o.org_id = $1",
            // A target whose output name isn't known may be the one meant
            // (PG names this one `org_id`, after the sublink's target).
            "SELECT DISTINCT ON (org_id) (SELECT t.owner_id AS org_id) FROM owners o \
             JOIN tools t ON t.owner_id = o.id WHERE o.org_id = $1",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn grouping_and_key_shortcuts_refuse_what_pg_reads_differently() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE gk (k integer, a integer, b integer);
             CREATE TABLE ua (id bigint);
             CREATE TABLE ub (id double precision);
             CREATE TABLE tz (ts timestamp);
             CREATE TABLE fwd (id integer PRIMARY KEY);
             CREATE FUNCTION eq_int_text(integer, text) RETURNS boolean
                LANGUAGE sql IMMUTABLE STRICT AS 'SELECT true';
             CREATE OPERATOR public.= (LEFTARG = integer, RIGHTARG = text, FUNCTION = eq_int_text);
             CREATE TABLE ti (id integer PRIMARY KEY);",
        )
        .unwrap();
        for sql in [
            // An aggregate is one value per group, not per evaluation.
            "SELECT DISTINCT count(*) FROM gk GROUP BY k",
            // `GROUP BY (1, 2)` is the two target positions.
            "SELECT a, b FROM gk GROUP BY (1, 2)",
            // The merged `id` is a `double precision` value two `bigint`
            // ids both convert to.
            "SELECT ua.id FROM ua JOIN ub USING (id) \
             WHERE id = '9007199254740992'::bigint GROUP BY ua.id",
            // A cross-type equality need not fix one grouping value.
            "SELECT ts FROM tz \
             WHERE ts = TIMESTAMPTZ '2024-03-10 07:30:00+00' GROUP BY ts",
            // `fwd` here is the later CTE (two rows), not the table.
            "WITH RECURSIVE a AS (SELECT id FROM fwd WHERE id = 1), \
             fwd(id) AS (VALUES (1), (1)) SELECT id FROM a",
            // `ARRAY['1']` is `text[]`: the user's `(integer, text)` operator.
            "SELECT id FROM ti WHERE id = ANY(ARRAY['1'])",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
        // The same shapes PG reads as one value still prove one row.
        db.apply_sql("CREATE TABLE ua2 (id bigint PRIMARY KEY);")
            .unwrap();
        for sql in [
            "SELECT ua.id FROM ua JOIN ua2 USING (id) WHERE id = $1 GROUP BY ua.id",
            "SELECT k FROM gk WHERE k = 1 GROUP BY (k)",
            "SELECT id FROM ti WHERE id = ANY(ARRAY[1])",
        ] {
            assert!(select_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn an_aggregate_carries_the_lowest_level_of_its_variables() {
        let db = catalog();
        // The FILTER reads this level's `t.owner_id` and the outer `o.id`:
        // the lowest level is the subquery's, so it collapses its rows.
        assert!(select_one(
            &db,
            "SELECT o.id, totals.n FROM owners o \
             LEFT JOIN LATERAL ( \
                SELECT count(*) FILTER (WHERE t.owner_id = o.id) AS n FROM tools t \
             ) totals ON true \
             WHERE o.id = $1",
        ));
        assert!(select_one(
            &db,
            "SELECT o.id, totals.n FROM owners o \
             LEFT JOIN LATERAL ( \
                SELECT count(t.id + o.id) AS n FROM tools t \
             ) totals ON true \
             WHERE o.id = $1",
        ));
        // Every variable is outer: the aggregate is the outer level's, so a
        // scalar subquery over it returns a row per `tools` row.
        let outer = view(
            &db,
            "SELECT (SELECT count(o.id) FROM tools t) FROM owners o WHERE o.id = $1",
        );
        let selects: Vec<&SelectStmt> = outer
            .tree
            .nodes()
            .filter_map(|(node, _)| match node {
                NodeRef::SelectStmt(select) => Some(select),
                _ => None,
            })
            .collect();
        assert_eq!(selects.len(), 2);
        assert!(!select_at_most_one_row(&db, &outer, selects[1]));
    }

    #[test]
    fn a_scalar_sublink_uses_the_visible_ctes_and_aggregate_types() {
        let db = catalog();
        assert!(select_one(
            &db,
            "WITH o AS (SELECT id, tool_id FROM owners WHERE id = $1) \
             SELECT t.name FROM tools t WHERE t.id = (SELECT tool_id FROM o)",
        ));
        assert!(select_one(
            &db,
            "WITH o AS (SELECT id, tool_id FROM owners WHERE id = $1) \
             SELECT t.name FROM tools t WHERE t.id = (SELECT o.tool_id FROM o)",
        ));
        assert!(statement_one(
            &db,
            "WITH o AS (SELECT id, tool_id FROM owners WHERE id = $1) \
             UPDATE tools SET name = 'x' \
             WHERE id = (SELECT tool_id FROM o) RETURNING id",
        ));
        // An aggregate target is typed by the resolved function.
        assert!(select_one(
            &db,
            "SELECT o.id FROM owners o WHERE o.id = (SELECT max(id) FROM owners)",
        ));
        assert!(select_one(
            &db,
            "SELECT o.id FROM owners o WHERE o.id = (SELECT count(*) FROM tools)",
        ));
        // A correlated sublink is still not a fixed value.
        assert!(!select_one(
            &db,
            "SELECT o.id FROM owners o \
             WHERE o.id = (SELECT tool_id FROM owners WHERE id = o.id)",
        ));
    }

    #[test]
    fn a_row_constructor_equality_is_per_column() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT p.v FROM pairs p WHERE (p.a, p.b) = ($1, $2)",
        ));
        assert!(select_one(
            &db,
            "SELECT p.v FROM pairs p WHERE ROW(p.a, p.b) = ROW($1, $2)",
        ));
        for sql in [
            "SELECT p.v FROM pairs p WHERE (p.a, p.b) <> ($1, $2)",
            "SELECT p.v FROM pairs p WHERE (p.a, p.b) < ($1, $2)",
            "SELECT p.v FROM pairs p WHERE \
             (p.a, p.b) IS NOT DISTINCT FROM ($1, $2)",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn a_single_element_in_or_any_is_an_equality() {
        let db = catalog();
        assert!(select_one(&db, "SELECT id FROM owners WHERE id IN ($1)"));
        assert!(select_one(
            &db,
            "SELECT id FROM owners WHERE id = ANY(ARRAY[$1::bigint])",
        ));
        for sql in [
            "SELECT id FROM owners WHERE id IN ($1, $2)",
            "SELECT id FROM owners WHERE id = ANY($1::bigint[])",
            "SELECT id FROM owners WHERE id <> ALL(ARRAY[$1::bigint])",
            "SELECT id FROM owners WHERE id NOT IN ($1)",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
    }

    #[test]
    fn a_using_merged_column_is_the_joins_side() {
        let db = catalog();
        assert!(select_one(
            &db,
            "SELECT o.id FROM owners o JOIN tools t USING (id) WHERE id = $1",
        ));
        assert!(select_one(
            &db,
            "SELECT o.id FROM owners o LEFT JOIN tools t USING (id) WHERE id = $1",
        ));
        assert!(select_one(
            &db,
            "SELECT t.name FROM owners o RIGHT JOIN tools t USING (id) WHERE id = $1",
        ));
        // A FULL join merges the columns with COALESCE, which isn't a plain
        // column (and the join itself can emit unmatched rows).
        assert!(!select_one(
            &db,
            "SELECT o.id FROM owners o FULL JOIN tools t USING (id) WHERE id = $1",
        ));
        // The unqualified name lands on a side whose key isn't fixed.
        assert!(!select_one(
            &db,
            "SELECT o.id FROM owners o JOIN tools t USING (id) WHERE o.org_id = $1",
        ));
    }

    #[test]
    fn a_non_recursive_cte_in_a_recursive_with_is_judged() {
        let db = catalog();
        assert!(select_one(
            &db,
            "WITH RECURSIVE r AS (SELECT 1 AS n) SELECT n FROM r",
        ));
        assert!(statement_one(
            &db,
            "WITH RECURSIVE r AS (SELECT 1 AS n) SELECT n FROM r",
        ));
        assert!(select_one(
            &db,
            "WITH RECURSIVE r AS (SELECT id FROM owners WHERE id = $1) \
             SELECT id FROM r",
        ));
        // A body that reads its own name stays a give-up.
        assert!(!select_one(
            &db,
            "WITH RECURSIVE r AS ( \
                SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 5 \
             ) SELECT n FROM r",
        ));
    }

    #[test]
    fn cross_cutting_rules_hold_together() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE nt (id int PRIMARY KEY);
             CREATE TABLE np (id int PRIMARY KEY);
             CREATE TABLE no (id text PRIMARY KEY);",
        )
        .unwrap();
        for sql in [
            // The scalar operand reads a VALUES column whose type PG
            // resolves across both rows (`double precision`), not `int`.
            "WITH c(v) AS (VALUES (1), ('9007199254740992'::double precision)) \
             SELECT id FROM keys WHERE id = (SELECT max(v) FROM c)",
            // A grouping key fixed by a nullable side whose preserved side
            // isn't determined: `quote_nullable(no.id)` differs between the
            // matched and the null-extended `np` rows.
            "SELECT nt.id FROM nt, np LEFT JOIN no ON no.id = 'a' AND np.id = 1 \
             WHERE nt.id = length(quote_nullable(no.id)) GROUP BY nt.id",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
        assert!(select_one(
            &db,
            "SELECT nt.id FROM nt, np LEFT JOIN no ON no.id = 'a' \
             WHERE np.id = 1 AND nt.id = length(quote_nullable(no.id)) GROUP BY nt.id",
        ));
    }

    #[test]
    fn per_row_and_nullable_items_are_fixed_only_after_what_they_depend_on() {
        let mut db = catalog();
        db.apply_sql(
            "CREATE TABLE sk (k bigint PRIMARY KEY);
             CREATE TABLE su (id double precision);
             CREATE TABLE sp (id bigint PRIMARY KEY);
             CREATE TABLE sq (id bigint PRIMARY KEY);
             CREATE TABLE lateral_rows (id integer PRIMARY KEY);
             CREATE TABLE gt (id integer PRIMARY KEY);
             CREATE TABLE gp (id integer PRIMARY KEY);
             CREATE TABLE outer_input (lookup bigint PRIMARY KEY);
             CREATE TABLE star_inputs (x integer, lookup double precision);
             CREATE TABLE lookup_keys (id bigint PRIMARY KEY);",
        )
        .unwrap();
        for sql in [
            // `id` in the first join's ON is `su.id` (that ON sees only its
            // own inputs), not the other join's merged `id`.
            "SELECT sk.k FROM (sk JOIN su ON sk.k = id) \
             CROSS JOIN (sp JOIN sq USING (id)) WHERE sp.id = 1 GROUP BY sk.k",
            // A LATERAL item is one row per row to its left, not one fixed
            // row of the level.
            "SELECT x.id FROM lateral_rows t \
             CROSS JOIN LATERAL (SELECT t.id AS id LIMIT 1) x GROUP BY x.id",
            "SELECT t.id FROM lateral_rows t CROSS JOIN LATERAL \
             (SELECT s.id FROM lateral_rows s WHERE s.id = t.id LIMIT 1) x \
             WHERE t.id = x.id",
            // A single-row CTE on a nullable side is null-extended on some
            // rows until its preserved side is fixed.
            "WITH s AS (SELECT 1 AS id) SELECT gt.id FROM gt \
             CROSS JOIN (gp LEFT JOIN s ON gp.id = 1) \
             WHERE gt.id = length(quote_nullable(s.id)) GROUP BY gt.id",
            // `s(x)` renames the first of `i.*`'s columns only: `lookup` is
            // still `s`'s (float8), not the outer `o.lookup`.
            "SELECT z.id FROM outer_input o CROSS JOIN LATERAL ( \
                SELECT w.id FROM (SELECT i.* FROM star_inputs i LIMIT 1) s(x) \
                CROSS JOIN LATERAL (SELECT k.id FROM lookup_keys k WHERE k.id = lookup) w \
             ) z WHERE o.lookup = 1",
        ] {
            assert!(!select_one(&db, sql), "{sql}");
        }
        // Once the items it reads are fixed, a LATERAL item is too.
        assert!(select_one(
            &db,
            "SELECT x.id FROM lateral_rows t \
             CROSS JOIN LATERAL (SELECT t.id AS id LIMIT 1) x WHERE t.id = 1 GROUP BY x.id",
        ));
    }

    /// The schema of the single-row proofs real projects needed.
    fn projects_catalog() -> PgCatalog {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE jobs (
                id bigint PRIMARY KEY,
                ws bigint,
                state text NOT NULL,
                retired_at timestamptz
             );
             CREATE TABLE posts (id bigint PRIMARY KEY, title text NOT NULL);
             CREATE TABLE inserted (id bigint PRIMARY KEY, x text);
             CREATE TABLE runs (
                id bigint PRIMARY KEY,
                ws bigint NOT NULL,
                state text NOT NULL,
                retired_at timestamptz
             );
             CREATE UNIQUE INDEX ON runs (ws)
                WHERE state IN ('queued', 'running', 'done') AND retired_at IS NULL;
             CREATE TABLE slots (id bigint PRIMARY KEY, n int NOT NULL, k bigint NOT NULL);
             CREATE UNIQUE INDEX ON slots (k) WHERE n IN (1, 2);
             CREATE TABLE users (
                id bigint PRIMARY KEY,
                email text NOT NULL,
                login text NOT NULL,
                principal text UNIQUE
             );
             CREATE UNIQUE INDEX ON users (lower(email));
             CREATE INDEX ON users (upper(login));
             CREATE COLLATION ci (
                provider = icu, locale = 'und-u-ks-level2', deterministic = false
             );
             CREATE TABLE ci_users (id bigint PRIMARY KEY, email text COLLATE ci NOT NULL);
             CREATE UNIQUE INDEX ON ci_users (lower(email));
             CREATE SCHEMA other;
             CREATE FUNCTION public.norm(v text) RETURNS text IMMUTABLE LANGUAGE sql
                AS $$ SELECT lower(v) $$;
             CREATE FUNCTION other.norm(v text) RETURNS text IMMUTABLE LANGUAGE sql
                AS $$ SELECT v $$;
             CREATE TABLE handles (id bigint PRIMARY KEY, handle text NOT NULL);
             SET search_path = other, public;
             CREATE UNIQUE INDEX ON public.handles (norm(handle));
             RESET search_path;
             CREATE TABLE builds (
                id bigint PRIMARY KEY,
                project_id bigint NOT NULL,
                arch text NOT NULL,
                created_at timestamptz NOT NULL
             );
             CREATE VIEW cur AS
                SELECT DISTINCT ON (project_id, arch) id, project_id, arch FROM builds
                ORDER BY project_id, arch, created_at DESC;
             CREATE VIEW cur_hidden AS
                SELECT DISTINCT ON (project_id, arch) id, project_id FROM builds
                ORDER BY project_id, arch, created_at DESC;
             CREATE VIEW cur_set AS
                SELECT DISTINCT ON (project_id, arch) id, project_id, arch,
                       generate_series(1, 2) AS n
                FROM builds ORDER BY project_id, arch, created_at DESC;
             CREATE VIEW all_builds AS SELECT id, project_id, arch FROM builds;
             CREATE TABLE cnaes (codigo integer PRIMARY KEY, nome text);
             CREATE TYPE kind AS ENUM ('a', 'b');
             CREATE TABLE kinds (k kind PRIMARY KEY, label text);
             CREATE TABLE empresas (id bigint PRIMARY KEY, cnae text, kind text);",
        )
        .unwrap();
        db
    }

    #[test]
    fn an_in_over_a_one_row_subquery_is_an_equality() {
        let db = projects_catalog();
        assert!(statement_one(
            &db,
            "UPDATE jobs SET state = 'x' \
             WHERE id IN (SELECT id FROM jobs WHERE state = 'a' LIMIT 1) RETURNING id",
        ));
        assert!(select_one(
            &db,
            "SELECT state FROM jobs WHERE id IN (SELECT id FROM jobs ORDER BY id LIMIT 1)",
        ));
        assert!(select_one(
            &db,
            "SELECT state FROM jobs WHERE id = ANY (SELECT max(id) FROM jobs)",
        ));
        // Several rows match several keys.
        assert!(!statement_one(
            &db,
            "UPDATE jobs SET state = 'x' \
             WHERE id IN (SELECT id FROM jobs WHERE state = 'a') RETURNING id",
        ));
        assert!(!select_one(
            &db,
            "SELECT state FROM jobs WHERE id IN (SELECT id FROM jobs LIMIT 2)",
        ));
        // A subquery reading the row it is tested against is one row per
        // row: every row can match its own.
        assert!(!select_one(
            &db,
            "SELECT state FROM jobs \
             WHERE id IN (SELECT o.id FROM jobs o WHERE o.ws = jobs.ws LIMIT 1)",
        ));
        assert!(!select_one(
            &db,
            "SELECT state FROM jobs WHERE id NOT IN (SELECT id FROM jobs LIMIT 1)",
        ));
        assert!(!select_one(
            &db,
            "SELECT state FROM jobs WHERE ws IN (SELECT ws FROM jobs LIMIT 1)",
        ));
        assert!(!select_one(
            &db,
            "SELECT state FROM jobs WHERE id <> ANY (SELECT id FROM jobs LIMIT 1)",
        ));
    }

    #[test]
    fn a_spread_is_no_single_value_or_row() {
        let db = projects_catalog();
        // An aggregate without GROUP BY is one row however many rows a
        // spread expands to.
        assert!(statement_one(
            &db,
            "WITH v(title) AS (VALUES $..titles {title}) SELECT count(*) AS n FROM v",
        ));
        assert!(statement_one(
            &db,
            "SELECT count(*) FROM posts WHERE title IN $..ts",
        ));
        assert!(statement_one(
            &db,
            "WITH a AS (INSERT INTO inserted (id, x) VALUES $..rows {id, x} RETURNING id) \
             SELECT (SELECT count(*) FROM a) AS n",
        ));
        // A regular parameter beside a spread is still one value.
        assert!(statement_one(
            &db,
            "SELECT title FROM posts WHERE id = $id AND title IN $..ts",
        ));
        // A key IN a spread is one row per item.
        assert!(!statement_one(
            &db,
            "SELECT title FROM posts WHERE id IN $..ids",
        ));
        // A spread's row is any number of rows.
        assert!(!statement_one(
            &db,
            "INSERT INTO inserted (id, x) VALUES $..rows {id, x} RETURNING id",
        ));
        assert!(!statement_one(
            &db,
            "WITH v(title) AS (VALUES $..titles {title}) SELECT title FROM v",
        ));
        assert!(!statement_one(
            &db,
            "SELECT p.title FROM posts p \
             JOIN (VALUES $..ids {id}) v(id) ON v.id::bigint = p.id",
        ));
        assert!(!statement_one(
            &db,
            "SELECT DISTINCT title FROM posts WHERE title IN $..ts GROUP BY title",
        ));
    }

    #[test]
    fn a_sublink_inside_a_scalar_subquery_keeps_it_a_value() {
        let db = projects_catalog();
        assert!(select_one(
            &db,
            "SELECT id FROM jobs \
             WHERE id = (SELECT id FROM jobs WHERE EXISTS (SELECT 1 FROM posts) LIMIT 1)",
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM jobs \
             WHERE id = (SELECT id FROM jobs WHERE id IN (SELECT id FROM posts) LIMIT 1)",
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM jobs \
             WHERE id = (SELECT id FROM jobs WHERE id NOT IN (SELECT id FROM posts) LIMIT 1)",
        ));
        // A nested query naming its own relation's column first.
        assert!(select_one(
            &db,
            "SELECT id FROM jobs \
             WHERE id = (SELECT j.id FROM jobs j \
                         WHERE EXISTS (SELECT 1 FROM posts p WHERE p.id = j.id) LIMIT 1)",
        ));
        // The nested query reads the outer row: one value per row.
        assert!(!select_one(
            &db,
            "SELECT id FROM jobs \
             WHERE id = (SELECT j.id FROM jobs j \
                         WHERE EXISTS (SELECT 1 FROM posts p WHERE p.id = jobs.ws) LIMIT 1)",
        ));
        // A plain FROM subquery can't see its sibling `jobs`: `jobs.id` there
        // is the outer row's.
        assert!(!select_one(
            &db,
            "SELECT id FROM jobs \
             WHERE id = (SELECT x.id FROM jobs, (SELECT jobs.id AS id FROM posts) x LIMIT 1)",
        ));
    }

    #[test]
    fn an_equality_implies_an_in_partial_predicate() {
        let db = projects_catalog();
        assert!(select_one(
            &db,
            "SELECT id FROM runs WHERE ws = $1 AND state = 'done' AND retired_at IS NULL",
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM runs WHERE ws = $1 AND 'queued' = state AND retired_at IS NULL",
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM runs \
             WHERE ws = $1 AND state IN ('done', 'queued') AND retired_at IS NULL",
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM slots WHERE k = $1 AND n = 2",
        ));
        // A value outside the predicate's list, a list that isn't a subset,
        // or a missing conjunct proves nothing.
        assert!(!select_one(
            &db,
            "SELECT id FROM runs WHERE ws = $1 AND state = 'gone' AND retired_at IS NULL",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM runs \
             WHERE ws = $1 AND state IN ('done', 'gone') AND retired_at IS NULL",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM runs WHERE ws = $1 AND state = 'done'",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM runs WHERE ws = $1 AND state <> 'done' AND retired_at IS NULL",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM slots WHERE k = $1 AND n = 3",
        ));
    }

    #[test]
    fn a_unique_expression_index_keys_its_call() {
        let db = projects_catalog();
        assert!(select_one(
            &db,
            "SELECT id FROM users WHERE lower(email) = lower($1)",
        ));
        assert!(select_one(
            &db,
            "SELECT u.id FROM users u WHERE $1 = pg_catalog.lower(u.email)",
        ));
        assert!(statement_one(
            &db,
            "UPDATE users SET login = $2 WHERE lower(email) = $1 RETURNING id",
        ));
        // Another call, another column, or no unique index.
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE upper(email) = $1",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE lower(login) = $1",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE upper(login) = $1",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE email = lower($1)",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM users WHERE lower(email || '') = $1",
        ));
        // A nondeterministic collation is never trusted, as for a column key.
        assert!(!select_one(
            &db,
            "SELECT id FROM ci_users WHERE lower(email) = $1",
        ));
        // An index made under `search_path = other, public` keys
        // `other.norm`, while the query's `norm` is `public.norm` (on PG,
        // `norm(handle) = 'a'` matches both 'a' and 'A' there).
        assert!(!select_one(
            &db,
            "SELECT id FROM handles WHERE norm(handle) = $1",
        ));
        assert!(select_one(
            &db,
            "SELECT id FROM handles WHERE other.norm(handle) = $1",
        ));
    }

    #[test]
    fn a_rebuilt_unique_expression_index_keys_its_call() {
        // ALTER COLUMN TYPE rebuilds the index as pg_get_indexdef prints
        // it, `lower((v)::text)`: the cast to the parameter's type is the
        // coercion the query's `lower(v)` makes too.
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE vv (id bigint PRIMARY KEY, v varchar NOT NULL);
             CREATE UNIQUE INDEX ON vv (lower(v));
             ALTER TABLE vv ALTER v TYPE varchar(40);",
        )
        .unwrap();
        assert!(select_one(&db, "SELECT id FROM vv WHERE lower(v) = $1"));
        assert!(!select_one(&db, "SELECT id FROM vv WHERE upper(v) = $1"));
    }

    #[test]
    fn a_distinct_on_view_or_subquery_is_keyed_by_its_keys() {
        let db = projects_catalog();
        assert!(select_one(
            &db,
            "SELECT id FROM cur WHERE project_id = $1 AND arch = $2",
        ));
        assert!(select_one(
            &db,
            "SELECT c.i FROM cur c(i, p, a) WHERE c.p = $1 AND c.a = $2",
        ));
        assert!(select_one(
            &db,
            "SELECT b.id FROM (SELECT DISTINCT ON (project_id, arch) id, project_id, arch \
                               FROM builds ORDER BY project_id, arch, created_at DESC) b \
             WHERE b.project_id = $1 AND b.arch = $2",
        ));
        // One key column, a key the view doesn't output, a view that may
        // repeat a key's row, a view without DISTINCT ON.
        assert!(!select_one(&db, "SELECT id FROM cur WHERE project_id = $1",));
        assert!(!select_one(
            &db,
            "SELECT id FROM cur_hidden WHERE project_id = $1",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM cur_set WHERE project_id = $1 AND arch = $2",
        ));
        assert!(!select_one(
            &db,
            "SELECT id FROM all_builds WHERE project_id = $1 AND arch = $2",
        ));
        assert!(!select_one(
            &db,
            "SELECT b.id FROM (SELECT DISTINCT ON (project_id) id, project_id, arch \
                               FROM builds ORDER BY project_id, created_at DESC) b \
             WHERE b.arch = $1",
        ));
    }

    #[test]
    fn a_cast_or_lateral_column_determines_a_key() {
        let db = projects_catalog();
        assert!(select_one(
            &db,
            "SELECT e.id, x.nome FROM empresas e \
             LEFT JOIN cnaes x ON x.codigo = e.cnae::integer WHERE e.id = $1",
        ));
        assert!(select_one(
            &db,
            "SELECT e.id, k.label FROM empresas e \
             LEFT JOIN kinds k ON k.k = e.kind::text::kind WHERE e.id = $1",
        ));
        assert!(select_one(
            &db,
            "SELECT nome FROM cnaes WHERE codigo = $1::text::int",
        ));
        assert!(select_one(
            &db,
            "SELECT u.id FROM empresas e \
             CROSS JOIN LATERAL ( \
                SELECT CASE WHEN e.cnae IS NULL THEN 'a' ELSE 'b' END AS principal \
             ) h \
             LEFT JOIN users u ON u.principal = h.principal WHERE e.id = $1",
        ));
        // The cast reads an undetermined row.
        assert!(!select_one(
            &db,
            "SELECT e.id, x.nome FROM empresas e \
             LEFT JOIN cnaes x ON x.codigo = e.cnae::integer",
        ));
        // A lateral subquery of several rows.
        assert!(!select_one(
            &db,
            "SELECT u.id FROM empresas e \
             CROSS JOIN LATERAL (SELECT principal FROM users WHERE login = e.cnae) h \
             LEFT JOIN users u ON u.principal = h.principal WHERE e.id = $1",
        ));
    }
}
